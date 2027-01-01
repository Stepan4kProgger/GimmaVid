use eframe::egui;

use super::App;
use crate::theme;

/// Toast animation timings: a toast fades in when it appears, stays fully
/// visible for `TOAST_LIFETIME` seconds, then fades out before removal
/// (seconds).
const TOAST_FADE_IN: f32 = 0.20;
const TOAST_LIFETIME: f32 = 5.0;
const TOAST_FADE_OUT: f32 = 0.40;

/// One status-panel notification with its own fade timeline: it fades in
/// on appearance, stays fully visible for [`TOAST_LIFETIME`] seconds, then
/// fades out (either on timeout or when the user presses "×" – `closing`).
pub(super) struct Toast {
    // `pub(super)`: `App::notify` in `mod.rs` constructs the toasts.
    pub(super) msg: String,
    pub(super) born: std::time::Instant,
    /// Success (green) vs error (red).
    pub(super) ok: bool,
    /// Set on manual close – the fade-out starts immediately, the toast
    /// is removed once the fade finishes. `pub(super)`: the bottom panel in
    /// `mod.rs` starts the fade when the «×» button is clicked.
    pub(super) closing: Option<std::time::Instant>,
}

impl Toast {
    /// Opacity 0..1 for the current moment: fade in, hold, fade out.
    /// 0 means "the fade is over – remove me".
    fn alpha(&self, now: std::time::Instant) -> f32 {
        let age = now.duration_since(self.born).as_secs_f32();
        let fade_in = (age / TOAST_FADE_IN).min(1.0);
        let fade_out = match self.closing {
            Some(c) => 1.0 - (now.duration_since(c).as_secs_f32() / TOAST_FADE_OUT).min(1.0),
            None => 1.0 - ((age - TOAST_LIFETIME) / TOAST_FADE_OUT).clamp(0.0, 1.0),
        };
        fade_in.min(fade_out)
    }
}

impl App {
    /// Toast queue rendering for the bottom status panel (up to 3 slots):
    /// drops the toasts whose fade has finished, flags `animating` while any
    /// toast is mid-fade, draws the toast column (the caller places it in its
    /// horizontal row next to the diagnostics) and returns the index of a
    /// toast whose «×» button was clicked – the caller then starts its
    /// fade-out (the toast is removed once the fade finishes).
    pub(super) fn render_toasts(&mut self, ui: &mut egui::Ui) -> Option<usize> {
        let now = std::time::Instant::now();
        // Auto-hide: keep a toast while its fade is still running
        // (fade-in after appear, fade-out on timeout or manual close).
        self.toasts.retain(|t| t.alpha(now) > 0.0);
        let p = theme::palette(self.applied_dark);
        // The toast rows are read DIRECTLY from `self.toasts` inside the
        // layout closures (frame-perf pass 2026-12-30): the closures
        // capture `self.toasts` shared + the locals below only – no
        // pre-rendered Vec and no per-frame `msg` String clone.
        if self
            .toasts
            .iter()
            .any(|t| ((t.alpha(now) * 255.0).round().clamp(0.0, 255.0) as u8) < 255)
        {
            self.animating = true; // a toast is fading – repaint soon
        }
        let mut closed: Option<usize> = None;
        ui.vertical(|ui| {
            if self.toasts.is_empty() {
                ui.label(egui::RichText::new("Готово").size(16.0));
            }
            for (i, t) in self.toasts.iter().enumerate() {
                // Fade the label by scaling its colour's alpha.
                let a = (t.alpha(now) * 255.0).round().clamp(0.0, 255.0) as u8;
                let base = if t.ok { p.success } else { p.danger };
                ui.horizontal(|ui| {
                    let faded =
                        egui::Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), a);
                    ui.colored_label(faded, egui::RichText::new(&t.msg).size(16.0));
                    // The close button fades too: a scoped visuals
                    // override (buttons read their colour from the
                    // widget styles).
                    ui.scope(|ui| {
                        let fg = ui.visuals().widgets.inactive.fg_stroke.color;
                        let faded_fg =
                            egui::Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), a);
                        ui.visuals_mut().widgets.inactive.fg_stroke =
                            egui::Stroke::new(1.0, faded_fg);
                        ui.visuals_mut().widgets.hovered.fg_stroke =
                            egui::Stroke::new(1.0, faded_fg);
                        if ui
                            .small_button(egui_phosphor::regular::X)
                            .on_hover_text("Скрыть уведомление")
                            .clicked()
                        {
                            closed = Some(i);
                        }
                    });
                });
            }
        });
        closed
    }
}
