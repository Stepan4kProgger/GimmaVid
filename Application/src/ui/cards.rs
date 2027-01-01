use eframe::egui;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

use super::{
    App, ItemView,
    dialogs::Confirm,
    helpers::{
        display_name, fmt_size, menu_item, plural, speed_eta_parts, status_color, status_word,
        trunc,
    },
    shell::{open_folder, open_url},
};
use crate::{download, state::Status, theme};

/// Download/history card geometry: filled rounded card with
/// generous padding, a slim status-coloured stripe on the left edge, and a
/// vertical gap between cards. All in layout points – they scale with the
/// UI-scale setting automatically.
const CARD_CORNER_RADIUS: f32 = 10.0;
const CARD_PAD_X: i8 = 14;
const CARD_PAD_Y: i8 = 10;
/// Left status stripe: width and its own rounding (a slim pill inset from
/// the card's rounded corners).
const CARD_STRIPE_W: f32 = 4.0;
const CARD_STRIPE_R: f32 = 2.0;
/// Vertical gap between cards in the list.
pub(super) const CARD_GAP: f32 = 8.0;

/// Progress-bar smoothing: how far the displayed fraction glides toward
/// the real one per repaint (a plain lerp factor; snaps when close).
const PROGRESS_LERP: f32 = 0.25;
/// Below this fraction-difference the bar is considered settled.
const PROGRESS_EPS: f32 = 0.002;

/// An action deferred from the history-table row menu: the rows callback of
/// `TableBuilder` cannot hold `&mut App`, so a menu click stores the action
/// and `App::history_table` applies it after the table is drawn. The same
/// actions are offered by the card context menu (`menu_action`).
pub(super) enum TableAction {
    Pause(Uuid),
    Resume(Uuid),
    Cancel(Uuid),
    Retry(Uuid),
    /// Delete with the file name (for the confirm message; `None` when the
    /// record has no file) and whether the file goes too (2026-12-30: the
    /// confirm dialog offers «Удалить из истории» / «Удалить полностью»).
    Delete(Uuid, Option<String>, bool),
    Details(String),
    Viewer(PathBuf, String),
    OpenFolder(PathBuf),
    OpenUrl(String),
}

/// Summary above the list: what is happening now, in plain words.
/// Queued downloads (waiting for a free slot – «Параллельные загрузки»)
/// are counted separately from the running ones. Rows are `Arc<ItemView>`
/// (plan C1 – the per-frame list merges the generation-cached history);
/// the counters deref through the Arc, so the body is unchanged.
pub(super) fn summary(rows: &[Arc<ItemView>], dark: bool) -> (String, egui::Color32) {
    let p = theme::palette(dark);
    let active: Vec<&ItemView> = rows
        .iter()
        .filter(|r| {
            (r.status.is_active() || r.status == Status::Paused) && r.status != Status::Queued
        })
        .map(|r| &**r)
        .collect();
    let queued = rows.iter().filter(|r| r.status == Status::Queued).count();
    let errors = rows.iter().filter(|r| r.status == Status::Error).count();

    if !active.is_empty() || queued > 0 {
        let mut parts: Vec<String> = Vec::new();
        if active.len() == 1 {
            let a = active[0];
            let word = if a.status == Status::Paused {
                "Приостановлено"
            } else {
                "Сейчас скачивается"
            };
            parts.push(format!("{word}: 1 файл ({}%)", a.progress));
        } else if !active.is_empty() {
            parts.push(format!(
                "Сейчас скачивается: {} {}",
                active.len(),
                plural(active.len(), "файл", "файла", "файлов")
            ));
        }
        if queued > 0 {
            parts.push(format!(
                "В очереди: {} {}",
                queued,
                plural(queued, "файл", "файла", "файлов")
            ));
        }
        (parts.join(" · "), p.info)
    } else if errors > 0 {
        (
            format!(
                "{} {} – требуется внимание",
                errors,
                plural(errors, "ошибка", "ошибки", "ошибок")
            ),
            p.danger,
        )
    } else if rows.is_empty() {
        (String::new(), p.muted)
    } else {
        ("Все загрузки завершены".to_string(), p.success)
    }
}

impl App {
    /// Download history as a compact table: the alternative rendering of
    /// the list, switched in «Расширенные настройки» → «Внешний вид» →
    /// «Вид истории». Cards stay the default view (user decision – the
    /// table is opt-in).
    ///
    /// The column set adapts to the panel width: a wide panel also shows
    /// progress/size/date, a narrow one keeps only name + status –
    /// the table must never overflow the panel. The wrap-safe rule of the
    /// cards (HANDOFF §3: one non-wrapping row stretches the scroll area's
    /// inner width) is honoured here through truncating labels (the name)
    /// and column floors; the row actions live in the right-click context
    /// menu (`menu_action`) – a menu keeps every row the same width.
    ///
    /// Row actions are DEFERRED ([`TableAction`]): the rows callback cannot
    /// hold `&mut self`, clicks are collected and applied after the table.
    pub(super) fn history_table(&mut self, ui: &mut egui::Ui, rows: &[Arc<ItemView>]) {
        use egui_extras::{Column, TableBuilder};

        let dark = self.applied_dark;
        // Wide enough for the full column set? Threshold in points, sized
        // so the measured auto columns + the name floor + cell margins fit
        // (~690 pt total).
        let avail = ui.available_width();
        let wide = avail >= 720.0;

        // Column widths are re-derived EVERY frame from the CURRENT
        // available width and the measured cell content, and the table
        // receives them as fully EXACT columns (user report 2026-12-31:
        // at startup the right columns were cut off and only a window
        // resize brought them back). egui_extras remembers per-table
        // column widths between frames (`TableState`): `auto` columns
        // keep the previous frame's width, so a layout measured against
        // a transient first-frame width persists until something forces
        // a clean re-measure. Exact columns leave nothing stale behind.
        // The measured strings are few and repeat across rows, so egui's
        // galley cache keeps this cheap per frame.
        let font13 = egui::FontId::proportional(13.0);
        let meas = |text: &str| -> f32 {
            ui.ctx().fonts_mut(|f| {
                f.layout_no_wrap(text.to_owned(), font13.clone(), egui::Color32::WHITE)
                    .rect
                    .width()
            })
        };
        // Widest status label and size string actually present in the
        // list, plus the widest header texts.
        let mut status_w = meas("Статус");
        let mut size_w = meas("Размер");
        for d in rows {
            status_w = status_w.max(meas(d.status.label()));
            if let Some(t) = d.total_bytes.map(fmt_size) {
                size_w = size_w.max(meas(&t));
            }
        }
        // egui_extras column widths are INNER widths: the cell margins and
        // the separators between the columns are ADDED on top (`table_width
        // = sum(widths) + column_spacing`). The columns below therefore
        // hold content widths only, and the name column subtracts the full
        // spacing (margins + separators) from the available width.
        let margin_x = ui.visuals().table.cell_margin.sum().x;
        let sep_w = ui.visuals().table.column_stroke.width;
        let status_c = status_w;
        let prog_c = meas("Прогресс").max(meas("100 %"));
        let size_c = size_w;
        let date_c = meas("Дата").max(meas("31.12.2026 23:59"));
        // The name column takes whatever is left after the fixed columns,
        // the cell margins and the separators; the floors keep the old
        // minimums.
        let name_c = if wide {
            let spacing = margin_x * 5.0 + sep_w * 4.0;
            let fixed = status_c + prog_c + size_c + date_c + spacing;
            (avail - fixed).max(140.0)
        } else {
            let spacing = margin_x * 2.0 + sep_w;
            (avail - status_c - spacing).max(100.0)
        };
        // Row click regions (2026-12-30, user request – same treatment as
        // the cards): the «Действия» column is GONE; every row is a click
        // target – left click opens «Свойства», right click opens the
        // actions menu. The cell rectangles are collected here and the
        // regions are registered AFTER the table: the cells hold only
        // non-interactive labels now, so nothing competes for the clicks.
        // Frame-perf pass: the index into `rows` is stored (not the `Uuid`),
        // so the post-table loop resolves each row in O(1) via `rows.get`
        // instead of a linear `rows.iter().find` per row.
        let mut row_rects: Vec<(usize, egui::Rect)> = Vec::new();
        // C3 residual (verified against egui_extras 0.38.1, 2026-12-31):
        // `TableBody::rows` is virtualized, so only visible rows (±1) are
        // allocated – but the raw rect of a partially scrolled TOP row
        // overhangs the body by up to one row height, over the header and
        // the hint line, and egui's hit-test gives a tie to the LAST
        // allocated widget → a click on the header/hint strip would open
        // «Свойства» of a row the user can barely see. The visible body
        // viewport is captured from the first cell ui; every row rect is
        // intersected with it before registration, and degenerate (zero
        // or negative) intersections are skipped entirely.
        let mut body_clip: Option<egui::Rect> = None;

        // The hint lives as a small dim line ABOVE the table (not as a row
        // tooltip): a row-level tooltip would win over the name label's
        // full-name tooltip (it is allocated later = topmost), and the
        // full name is the more useful text there.
        ui.add(
            egui::Label::new(
                egui::RichText::new(
                    "Левый клик по строке – свойства записи, правый клик – действия.",
                )
                .weak()
                .size(12.0),
            )
            .wrap(),
        );
        ui.add_space(2.0);

        let mut table = TableBuilder::new(ui)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            // The table fills the panel space left below the summary and
            // scrolls INSIDE it (the card ScrollArea is not used here).
            .auto_shrink([false, false]);
        table = table.column(Column::exact(name_c)); // Название
        table = table.column(Column::exact(status_c)); // Статус
        if wide {
            table = table
                .column(Column::exact(prog_c)) // Прогресс
                .column(Column::exact(size_c)) // Размер
                .column(Column::exact(date_c)); // Дата
        }

        table
            .header(26.0, |mut header| {
                header.col(|ui| {
                    ui.strong(egui::RichText::new("Название").size(13.0));
                });
                header.col(|ui| {
                    ui.strong(egui::RichText::new("Статус").size(13.0));
                });
                if wide {
                    header.col(|ui| {
                        ui.strong(egui::RichText::new("Прогресс").size(13.0));
                    });
                    header.col(|ui| {
                        ui.strong(egui::RichText::new("Размер").size(13.0));
                    });
                    header.col(|ui| {
                        ui.strong(egui::RichText::new("Дата").size(13.0));
                    });
                }
            })
            .body(|body| {
                body.rows(34.0, rows.len(), |mut row| {
                    let d = &rows[row.index()];
                    // Union of the cell rects = the whole row.
                    let mut row_rect: Option<egui::Rect> = None;
                    let cell = |rect: Option<egui::Rect>, r: egui::Rect| {
                        Some(rect.map_or(r, |u| u.union(r)))
                    };
                    // --- Название: a truncating label (never stretches the
                    // column) + the full name in the tooltip.
                    let (r, _) = row.col(|ui| {
                        // The cell ui's clip IS the visible body viewport
                        // (ScrollArea clip inherited by the cells) – capture
                        // it once for all rows (see the `body_clip` comment).
                        if body_clip.is_none() {
                            body_clip = Some(ui.clip_rect());
                        }
                        let name = display_name(d);
                        ui.add(
                            egui::Label::new(egui::RichText::new(name).strong().size(14.0))
                                .wrap_mode(egui::TextWrapMode::Truncate),
                        )
                        .on_hover_text(egui::RichText::new(name));
                    });
                    row_rect = cell(row_rect, r);
                    // --- Статус: the same colour as the card label.
                    let (r, _) = row.col(|ui| {
                        ui.colored_label(
                            status_color(d.status, dark),
                            egui::RichText::new(d.status.label()).size(13.0),
                        );
                    });
                    row_rect = cell(row_rect, r);
                    if wide {
                        // --- Прогресс: a plain percent – the gliding bar
                        // (progress_display) stays a card-view feature; the
                        // table is the compact view. Indeterminate stages
                        // (Анализ/Объединение/Завершение) show «…».
                        let (r, _) = row.col(|ui| {
                            let indeterminate = d.status.is_active()
                                && matches!(
                                    d.status,
                                    Status::Analyzing | Status::Merging | Status::Finalizing
                                );
                            let determinate = (d.status.is_active() || d.status == Status::Paused)
                                && !indeterminate;
                            let text = if indeterminate {
                                "…".to_string()
                            } else if determinate {
                                format!("{} %", d.progress)
                            } else {
                                "–".to_string()
                            };
                            ui.add(
                                egui::Label::new(egui::RichText::new(text).size(13.0))
                                    .wrap_mode(egui::TextWrapMode::Truncate),
                            );
                        });
                        row_rect = cell(row_rect, r);
                        // --- Размер: total bytes of the download, dimmed.
                        let (r, _) = row.col(|ui| {
                            let text = d.total_bytes.map(fmt_size).unwrap_or_else(|| "–".into());
                            ui.add(
                                egui::Label::new(egui::RichText::new(text).size(13.0).weak())
                                    .wrap_mode(egui::TextWrapMode::Truncate),
                            );
                        });
                        row_rect = cell(row_rect, r);
                        // --- Дата: the start date, same format as the card
                        // meta line, dimmed.
                        let (r, _) = row.col(|ui| {
                            let text = d.started_at.format("%d.%m.%Y %H:%M").to_string();
                            ui.add(
                                egui::Label::new(egui::RichText::new(text).size(13.0).weak())
                                    .wrap_mode(egui::TextWrapMode::Truncate),
                            );
                        });
                        row_rect = cell(row_rect, r);
                    }
                    if let Some(rect) = row_rect {
                        // Clip to the visible body viewport before pushing:
                        // the overhang of a partially scrolled row (and the
                        // «+1» row below the bottom) must not become a click
                        // region. Degenerate intersections are skipped.
                        if let Some(clip) = body_clip {
                            let clipped = rect.intersect(clip);
                            if clipped.is_positive() {
                                row_rects.push((row.index(), clipped));
                            }
                        }
                    }
                });
            });

        // Row click regions + context menus (see the `row_rects` comment).
        // Menu clicks are DEFERRED into `action` per row (the popup closure
        // cannot hold `&mut self`) and applied right after. `row_rects`
        // stores the row INDEX, so `rows.get` resolves each row in O(1).
        for (idx, rect) in &row_rects {
            let Some(d) = rows.get(*idx) else {
                continue;
            };
            let rid = egui::Id::unique(("history_row_region", d.id));
            let resp = ui.interact(*rect, rid, egui::Sense::click());
            if resp.clicked() {
                self.properties = Some(d.id);
            }
            let mut action: Option<TableAction> = None;
            egui::Popup::context_menu(&resp).show(|ui| {
                menu_action(ui, d, &mut action);
            });
            if let Some(a) = action {
                self.apply_table_action(a);
            }
        }
    }

    /// Apply one deferred action from the history-table row menus / context
    /// menus (2026-12-30): shared by `history_table` and the card context
    /// menus in `item_ui`.
    fn apply_table_action(&mut self, a: TableAction) {
        match a {
            TableAction::Pause(id) => {
                download::pause(&self.state, id);
            }
            TableAction::Resume(id) => {
                download::resume(self.state.clone(), id);
            }
            TableAction::Cancel(id) => self.confirm = Some(Confirm::CancelDownload(id)),
            TableAction::Retry(id) => {
                download::retry(self.state.clone(), id);
            }
            TableAction::Delete(id, name, with_file) => {
                self.confirm = Some(Confirm::DeleteItem(id, name, with_file));
            }
            TableAction::Details(text) => self.error_details = Some(text),
            TableAction::Viewer(path, url) => {
                if path.is_file() {
                    self.request_viewer(path, url);
                } else {
                    self.notify("Файл не найден", false);
                }
            }
            TableAction::OpenFolder(dir) => open_folder(self.state.clone(), &dir),
            TableAction::OpenUrl(url) => open_url(self.state.clone(), url),
        }
    }

    /// One download/history card (a list row).
    ///
    /// A filled zinc card with rounded corners and generous
    /// padding, a hover highlight (the whole card lifts one step – also
    /// when the pointer is over one of its buttons), and a colored left
    /// border by status, the same colour as the status label.
    ///
    /// Compact interaction (2026-12-30, user request): the card shows only
    /// the ONE main action in its header (Готово → «Просмотреть»,
    /// Ошибка → «Повтор»); everything else lives in the right-click
    /// context menu. A left click on the card opens «Свойства» (the
    /// properties window). The click region is allocated BEFORE the
    /// content – egui gives a click to the topmost (latest-allocated)
    /// widget, so the visible buttons keep their own clicks.
    pub(super) fn item_ui(&mut self, ui: &mut egui::Ui, d: &ItemView) {
        let dark = self.applied_dark;
        let p = theme::palette(dark);

        // Click region for the whole card (left click – «Свойства», right
        // click – the actions menu). Position: the current layout cursor
        // (exact – the card starts here); height: remembered from the last
        // frame (`card_heights`, 120 pt default on the first frame) – the
        // content height is only known after the content is laid out, and
        // a one-frame lag on a height change is invisible in practice.
        let region_id = ui.scope_id().with(("history_card_region", d.id));
        let region_w = ui.available_width().max(0.0);
        let region_h = self.card_heights.get(&d.id).copied().unwrap_or(120.0);
        let region = ui.interact(
            egui::Rect::from_min_size(ui.cursor().min, egui::vec2(region_w, region_h)),
            region_id,
            egui::Sense::click(),
        );

        // `Frame::begin`/`Prepared` instead of `Frame::show`: the fill is
        // only decided AFTER the content is laid out and the hover state is
        // read – the frame background is painted at the very end (this is
        // egui's own documented pattern for dynamically coloured frames).
        let frame = egui::Frame::new()
            .corner_radius(CARD_CORNER_RADIUS)
            .inner_margin(egui::Margin::symmetric(CARD_PAD_X, CARD_PAD_Y))
            .stroke(egui::Stroke::new(1.0, p.border))
            .fill(p.card);
        let mut prepared = frame.begin(ui);
        {
            let ui = &mut prepared.content_ui;
            // Header: name + colored status. `Prepared` paints the card at
            // the content min_rect, so any non-wrapping row wider than the
            // panel would stretch the card past the window edge (observed
            // 2026-12-26 with long names in a narrow window). The name
            // therefore gets a fixed width – available width minus the
            // measured status badge and the item gap – and wraps inside it;
            // the RTL badge scope then takes the rest of the row.
            ui.horizontal(|ui| {
                let name = display_name(d);
                // Main-action button in the header (user request 2026-12-30):
                // «Просмотреть» (completed) / «Повтор» (error) sit to the
                // LEFT of the status badge instead of under the name. The
                // label is drawn every frame; only its MEASURED width is
                // memoized (see below).
                let btn: Option<(String, &'static str)> = match d.status {
                    Status::Completed => Some((
                        format!("{} Просмотреть", egui_phosphor::regular::PLAY),
                        "Смотреть скачанный видеофайл в окне просмотра",
                    )),
                    Status::Error => Some((
                        format!("{} Повтор", egui_phosphor::regular::ARROW_CLOCKWISE),
                        "Повторить загрузку с теми же настройками",
                    )),
                    _ => None,
                };
                // Body text style (the font a button actually uses) – read
                // once per card; cheap and needed for the button-width memo.
                let body_size = ui
                    .style()
                    .text_styles
                    .get(&egui::TextStyle::Body)
                    .map(|f| f.size)
                    .unwrap_or(13.0);
                // Frame-perf memo: the status badge width and the main-button
                // width depend ONLY on the status (fixed label text + font +
                // padding), so each distinct status is measured at most once
                // per frame instead of once per card. `Status` has no `Hash`,
                // so the memo is a small `Vec` with a linear scan (a handful
                // of distinct statuses per frame). `card_metrics` is cleared
                // at the top of every `ui()` frame.
                let cached = self
                    .card_metrics
                    .iter()
                    .find(|(s, _, _)| *s == d.status)
                    .map(|(_, bw, wbw)| (*bw, *wbw));
                let (badge_w, btn_w) = match cached {
                    Some(v) => v,
                    None => {
                        let badge_w = ui
                            .fonts_mut(|f| {
                                f.layout_no_wrap(
                                    d.status.label().to_string(),
                                    egui::FontId::proportional(14.0),
                                    egui::Color32::WHITE,
                                )
                            })
                            .size()
                            .x;
                        // text + button padding + frame stroke + small slack:
                        // the name may end up a hair narrower than ideal,
                        // but the row can never overflow the panel.
                        let btn_w = match &btn {
                            Some((label, _)) => {
                                let tw = ui
                                    .fonts_mut(|f| {
                                        f.layout_no_wrap(
                                            label.clone(),
                                            egui::FontId::proportional(body_size),
                                            egui::Color32::WHITE,
                                        )
                                    })
                                    .size()
                                    .x;
                                tw + 2.0 * ui.spacing().button_padding.x + 4.0
                            }
                            None => 0.0,
                        };
                        self.card_metrics.push((d.status, badge_w, btn_w));
                        (badge_w, btn_w)
                    }
                };
                let gap = ui.spacing().item_spacing.x;
                // Two gaps when the button is present: name↔badge-scope and
                // badge↔button (both are item spacings inside the row).
                let gaps = if btn.is_some() { 2.0 * gap } else { gap };
                let name_w = (ui.available_width() - badge_w - btn_w - gaps).max(40.0);
                ui.allocate_ui(egui::vec2(name_w, 0.0), |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(trunc(name, 70)).strong().size(16.0))
                            .wrap(),
                    )
                    .on_hover_text(egui::RichText::new(name));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.colored_label(
                        status_color(d.status, self.applied_dark),
                        egui::RichText::new(d.status.label()).strong().size(14.0),
                    );
                    // Added AFTER the badge inside the RTL scope, so the
                    // button lands to the LEFT of the status word.
                    if let Some((label, hover)) = &btn
                        && ui.button(label.as_str()).on_hover_text(*hover).clicked()
                    {
                        match d.status {
                            Status::Completed => {
                                let name = d.filename.clone().unwrap_or_default();
                                let path = d.directory.join(&name);
                                if name.is_empty() || !path.is_file() {
                                    self.notify("Файл не найден", false);
                                } else {
                                    self.request_viewer(path, d.url.clone());
                                }
                            }
                            Status::Error => {
                                download::retry(self.state.clone(), d.id);
                            }
                            _ => {}
                        }
                    }
                });
            });
            ui.add_space(4.0);

            match d.status {
                // Waiting for a free slot («Параллельные загрузки»): the
                // download has not started yet – no progress bar, only
                // «Отмена» (pausing a queued download is meaningless).
                Status::Queued => {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new("Скачивание начнётся, когда наступит его очередь")
                                .weak()
                                .size(14.0),
                        )
                        .wrap(),
                    );
                    // No visible button: queued downloads have no main
                    // action worth the space – «Отмена» lives in the
                    // right-click menu (see `menu_action`).
                }
                s if s.is_active() || s == Status::Paused => {
                    let pct = if s.is_active()
                        && matches!(s, Status::Analyzing | Status::Merging | Status::Finalizing)
                    {
                        None
                    } else {
                        Some(d.progress as f32 / 100.0)
                    };
                    // Determinate bars GLIDE toward the real percent
                    // instead of jumping on coarse (u8) progress updates;
                    // indeterminate ones (Analyzing/Merging/Finalizing)
                    // keep egui's own animation. Smoothing state lives in
                    // `self.progress_display`, keyed by download id.
                    let shown = match pct {
                        Some(target) if s.is_active() => {
                            let cur = self.progress_display.entry(d.id).or_insert(target);
                            if target < *cur {
                                // Retry/restart – snap back at once, never
                                // glide backwards.
                                *cur = target;
                            } else if target - *cur > PROGRESS_EPS {
                                *cur += (target - *cur) * PROGRESS_LERP;
                                self.animating = true;
                            } else {
                                *cur = target;
                            }
                            *cur
                        }
                        // Paused / indeterminate: static value, no state.
                        _ => {
                            self.progress_display.remove(&d.id);
                            pct.unwrap_or(0.0)
                        }
                    };
                    ui.add(
                        egui::ProgressBar::new(shown)
                            .animate(pct.is_none())
                            .fill(theme::ACCENT)
                            .desired_height(18.0),
                    );
                    // Caption under the progress bar in human language.
                    let caption = match pct {
                        Some(p) if s == Status::Paused => {
                            format!("Приостановлено: {}%, можно возобновить", (p * 100.0) as u8)
                        }
                        Some(p) => {
                            format!("{}% – {}", (p * 100.0) as u8, status_word(s))
                        }
                        None => s.label().to_string(),
                    };
                    ui.add(egui::Label::new(egui::RichText::new(caption).weak().size(14.0)).wrap());
                    // Speed / ETA / size – one compact dim line,
                    // only while the download is active (on pause the data is stale).
                    if s.is_active()
                        && let Some(line) = speed_eta_parts(d, "")
                    {
                        ui.add(
                            egui::Label::new(egui::RichText::new(line).weak().size(13.0)).wrap(),
                        );
                    }
                    // No button row (user decision 2026-12-30): an
                    // in-progress download has no single "main action"
                    // worth the space – everything is in the right-click
                    // menu (see `menu_action`).
                }
                Status::Completed => {
                    // No content of its own: the «Просмотреть» button lives
                    // in the header row, next to the «Готово» badge. The
                    // other actions («Открыть папку», «Открыть оригинал»,
                    // удаление) live in the right-click menu.
                }
                Status::Error => {
                    // A simple phrase; the technical text is in the "Details…" dialog.
                    // Wrapped like the header name so a narrow panel can't
                    // push the card past the window edge.
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new("Не удалось скачать – проверьте ссылку")
                                .size(16.0)
                                .color(theme::palette(self.applied_dark).danger),
                        )
                        .wrap(),
                    );
                    // The «Повтор» button lives in the header row, next to
                    // the «Ошибка» badge. The other actions («Подробности…»,
                    // «Открыть оригинал», удаление) live in the right-click
                    // menu.
                }
                // Cancelled: the card itself (name + meta line) stays;
                // «Удалить из истории» is in the right-click menu. The
                // empty arm keeps the match exhaustive.
                Status::Cancelled => {}
                _ => {}
            }

            // Path and dates – small dim text, the full path in the tooltip.
            // No YEAR in the card dates (user request 2026-12-30): the year
            // is noise for the elderly user on a fresh download; the full
            // date stays in the «Свойства» window and the table's Дата column.
            let mut meta = format!(
                "{} · начато {}",
                d.directory.display(),
                d.started_at.format("%d.%m %H:%M")
            );
            if let Some(e) = d.ended_at {
                meta.push_str(&format!(" · завершено {}", e.format("%d.%m %H:%M")));
            }
            ui.add_space(2.0);
            // Wrapping like the header name: a long path must never stretch
            // the card past the panel.
            ui.add(
                egui::Label::new(egui::RichText::new(trunc(&meta, 90)).weak().size(13.0)).wrap(),
            )
            .on_hover_text(egui::RichText::new(meta));
        }

        // Hover highlight: the frame rect is allocated with `Sense::hover`
        // AFTER the content widgets, so it ends up topmost – egui hovers all
        // non-interactive widgets above the topmost interactive one, hence
        // the whole card also lights up while a button inside it is hovered.
        let response = prepared.allocate_space(ui);
        // Remember the card height for NEXT frame's click region (see the
        // region allocation at the top of this method).
        self.card_heights.insert(d.id, response.rect.height());
        if response.hovered() {
            prepared.frame.fill = p.card_hover;
        }
        prepared.paint(ui);

        // Colored left border by status: a slim pill on the card's left
        // edge, painted after the frame so it sits on top (it covers the
        // 1 px border there – that is the point). It lives inside the left
        // padding, so it can never cover content. Inset vertically by the
        // corner radius to stay clear of the rounded corners.
        let rect = response.rect;
        let inset = CARD_CORNER_RADIUS;
        let stripe = egui::Rect::from_min_size(
            egui::pos2(rect.min.x, rect.min.y + inset),
            egui::vec2(CARD_STRIPE_W, (rect.height() - 2.0 * inset).max(0.0)),
        );
        if stripe.height() > CARD_STRIPE_W {
            ui.painter()
                .rect_filled(stripe, CARD_STRIPE_R, status_color(d.status, dark));
        }

        // --- Compact-card interaction (2026-12-30, user decisions) --------
        // Left click on the card – the «Свойства» window. A click on the
        // visible main-action button does NOT reach this region (the
        // buttons are allocated after it = topmost, egui rule).
        if region.clicked() {
            self.properties = Some(d.id);
        }
        // Right click – the actions menu (see `menu_action`). Clicks are
        // deferred into `action` (the popup closure cannot hold `&mut self`)
        // and applied right after – the same pattern as the history table.
        let mut action: Option<TableAction> = None;
        egui::Popup::context_menu(&region).show(|ui| {
            menu_action(ui, d, &mut action);
        });
        if let Some(a) = action {
            self.apply_table_action(a);
        }
        // Discoverability hint for the elderly user: shown when the pointer
        // rests on the card background. The name/meta labels carry their
        // own (more useful) tooltips and win on their own areas – they are
        // allocated after this region.
        region.on_hover_text("Левый клик – свойства записи, правый клик – меню действий");
    }
}

/// The actions menu of one history row – used by BOTH the history table's
/// right-click menu and the card's right-click context menu (2026-12-30,
/// compact-card rework): the same items, glyphs and hover texts everywhere.
/// A click is DEFERRED into `action` (see [`TableAction`]) – the menu
/// closure cannot hold `&mut App`/`&mut self`; the caller applies it right
/// after the popup is shown ([`App::apply_table_action`]).
fn menu_action(ui: &mut egui::Ui, d: &ItemView, action: &mut Option<TableAction>) {
    let id = d.id;
    match d.status {
        // Waiting for a free slot: pausing is meaningless, only «Отмена».
        Status::Queued => {
            menu_item(
                ui,
                egui_phosphor::regular::X,
                "Отмена",
                "Прекратить загрузку",
                action,
                || TableAction::Cancel(id),
            );
        }
        s if s.is_active() || s == Status::Paused => {
            if s == Status::Paused {
                menu_item(
                    ui,
                    egui_phosphor::regular::PLAY,
                    // Plan item A9: pause force-kills the child process
                    // and resume restarts the download – the UI wording
                    // must not promise a position resume.
                    "Продолжить с начала",
                    "Загрузка продолжится с начала – место паузы не сохраняется",
                    action,
                    || TableAction::Resume(id),
                );
            } else {
                menu_item(
                    ui,
                    egui_phosphor::regular::PAUSE,
                    "Пауза",
                    "Поставить загрузку на паузу (продолжение – с начала)",
                    action,
                    || TableAction::Pause(id),
                );
            }
            menu_item(
                ui,
                egui_phosphor::regular::X,
                "Отмена",
                "Прекратить загрузку",
                action,
                || TableAction::Cancel(id),
            );
        }
        Status::Completed => {
            menu_item(
                ui,
                egui_phosphor::regular::PLAY,
                "Просмотреть",
                "Смотреть скачанный видеофайл в окне просмотра",
                action,
                || {
                    let name = d.filename.clone().unwrap_or_default();
                    TableAction::Viewer(d.directory.join(&name), d.url.clone())
                },
            );
            menu_item(
                ui,
                egui_phosphor::regular::FOLDER_OPEN,
                "Открыть папку",
                "Открыть в проводнике папку с файлом",
                action,
                || TableAction::OpenFolder(d.directory.clone()),
            );
            // GLOBE glyph (user request 2026-12-30, same as the card
            // button).
            menu_item(
                ui,
                egui_phosphor::regular::GLOBE,
                "Открыть оригинал",
                "Открыть исходную ссылку на видео в браузере",
                action,
                || TableAction::OpenUrl(d.url.clone()),
            );
            // The confirm dialog offers BOTH «Удалить из истории» and
            // «Удалить полностью» (file + record) – the choice is made
            // there, not here.
            menu_item(
                ui,
                egui_phosphor::regular::TRASH,
                "Удалить",
                "Удалить запись из истории (файл – по выбору в диалоге)",
                action,
                || TableAction::Delete(id, d.filename.clone(), true),
            );
        }
        Status::Error => {
            menu_item(
                ui,
                egui_phosphor::regular::INFO,
                "Подробности…",
                "Показать технический текст ошибки",
                action,
                || {
                    TableAction::Details(
                        d.error
                            .clone()
                            .unwrap_or_else(|| "Текст ошибки недоступен".into()),
                    )
                },
            );
            menu_item(
                ui,
                egui_phosphor::regular::ARROW_CLOCKWISE,
                "Повтор",
                "Повторить загрузку с теми же настройками",
                action,
                || TableAction::Retry(id),
            );
            // GLOBE glyph (user request 2026-12-30).
            menu_item(
                ui,
                egui_phosphor::regular::GLOBE,
                "Открыть оригинал",
                "Открыть исходную ссылку в браузере – проверьте, что ссылка верная",
                action,
                || TableAction::OpenUrl(d.url.clone()),
            );
            // No file on disk for these records – the dialog offers
            // «Удалить из истории» only.
            menu_item(
                ui,
                egui_phosphor::regular::TRASH,
                "Удалить",
                "Убрать запись из истории",
                action,
                || TableAction::Delete(id, None, false),
            );
        }
        Status::Cancelled => {
            // No file on disk for these records – the dialog offers
            // «Удалить из истории» only.
            menu_item(
                ui,
                egui_phosphor::regular::TRASH,
                "Удалить",
                "Убрать запись из истории",
                action,
                || TableAction::Delete(id, None, false),
            );
        }
        _ => {}
    }
}
