// Plan C5: the per-frame logic of `App::ui` – everything that runs before
// the first widget of the frame. Split out of `mod.rs` WITHOUT any
// behaviour change: the blocks below are the original `ui()` statements,
// in the same order (`ui()` calls `begin_frame`, `open_viewer_if_probed`,
// the two drains, `handle_drops`, `handle_exit`, then the panels).

use eframe::egui;
use egui_webview::Url;
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use super::{
    App, UI_SCALE_MAX, UI_SCALE_MIN, VideoViewer, helpers::looks_like_url,
    shell::fit_window_to_screen, viewer_window_size,
};
use crate::{download, state::Status, updater::UpdaterState};

impl App {
    /// Frame preamble: repaint scheduling, per-frame memos, the deferred
    /// slider save (plan C2), theme, zoom, the first-frame window-fit check
    /// and the client area. No widgets.
    pub(super) fn begin_frame(&mut self, ui: &mut egui::Ui) {
        // Adaptive repaint: while an animation runs (toast fade, progress
        // smoothing – flags set during the previous frame's paint) repaint
        // quickly; the idle UI repaints every 500 ms.
        let repaint_ms = if self.animating { 50 } else { 500 };
        self.animating = false;
        ui.ctx()
            .request_repaint_after(Duration::from_millis(repaint_ms));

        // The card-header measurement memo is only valid within one frame
        // (fonts/spacing are constant per frame) – start every frame empty
        // (see `item_ui`).
        self.card_metrics.clear();

        // Plan C2: the deferred slider-save deadline – the idle repaint
        // cycle (500 ms, just above) guarantees the deadline frame arrives.
        if self
            .config_save_due
            .is_some_and(|due| Instant::now() >= due)
        {
            self.flush_config_save();
        }

        // Theme: follow the config, and in `Auto` mode the Windows theme too
        // (throttled registry check inside).
        self.refresh_theme();

        // UI scale from the config (the "Размер текста" slider in Advanced
        // settings): applied every frame so the slider takes effect at once
        // and the first-frame window-fit check sees the final zoom. This is
        // the single source of truth for zoom – Ctrl+scroll is overridden.
        {
            // From the per-frame config cache (kept in sync by
            // `update_config`) – no lock, no clone per frame.
            let scale = self
                .config_cached
                .ui_scale
                .clamp(UI_SCALE_MIN, UI_SCALE_MAX);
            let ctx = ui.ctx();
            if (ctx.zoom_factor() - scale).abs() > 1e-4 {
                ctx.set_zoom_factor(scale);
            }
        }

        // First frame: fit the window spawn if it does not fit on the screen
        // (the bottom edge goes past the desktop – see fit_window_to_screen).
        // If the window data is not ready yet – retry on the next frame.
        if !self.spawn_checked {
            self.spawn_checked = fit_window_to_screen(ui.ctx());
        }

        // Client-area size: the cap for the viewer window (viewer_window_size).
        self.app_area = [ui.max_rect().width(), ui.max_rect().height()];
    }

    /// Viewer window opening: the size probe reported – build the window
    /// at the video-derived size (fresh epoch id → default_size applies).
    /// No per-frame clone of `pending_viewer` (frame-perf pass): the
    /// probe slot is only drained while a viewer is pending, and the
    /// pending request is consumed with `take()` only once its path
    /// matches the report – its `source_url` is moved into the window
    /// then (once per open, not once per frame).
    pub(super) fn open_viewer_if_probed(&mut self) {
        if self.pending_viewer.is_some() {
            let reported = self.probe_slot.lock().ok().and_then(|mut g| g.take());
            if let Some((path, dims)) = reported {
                let matches = self.pending_viewer.as_ref().is_some_and(|p| p.path == path);
                if matches
                    && let Some(pending) = self.pending_viewer.take()
                    && let Ok(url) = Url::parse(&format!("http://127.0.0.1:{}/", pending.port))
                {
                    let size = viewer_window_size(dims, self.app_area);
                    tracing::info!(
                        "видео: окно просмотра {:.0}x{:.0} для {}",
                        size[0],
                        size[1],
                        path.display()
                    );
                    self.viewer_epoch += 1;
                    self.video_viewer = Some(VideoViewer {
                        path,
                        url,
                        source_url: pending.source_url,
                        size,
                        epoch: self.viewer_epoch,
                    });
                }
            }
        }
    }

    /// Drag&drop: winit's built-in handler (files only) feeds egui's
    /// `dropped_files` here. A link dropped into the window behaves like
    /// a link received from the extension – the download starts right away
    /// (user decision 2026-12-26). Browsers that drag selected link text
    /// carry the URL in the file list (IE-style); everything else that is
    /// not a URL gets the toast.
    /// Browser-link drag&drop: shelved 2026-12-26, see HANDOFF §3.
    /// The path vector is built ONLY when something was actually dropped
    /// (frame-perf pass): the common frame has empty `dropped_files`.
    pub(super) fn handle_drops(&mut self, ui: &mut egui::Ui) {
        if ui.ctx().input(|i| !i.raw.dropped_files.is_empty()) {
            let dropped: Vec<String> = ui.ctx().input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .map(|f| f.path().to_string_lossy().trim().to_string())
                    .collect()
            });
            let mut accepted = 0usize;
            for url in &dropped {
                if looks_like_url(url) {
                    download::start(self.state.clone(), url.clone(), None);
                    self.notify(format!("Получено: {url}"), true);
                    accepted += 1;
                }
            }
            if accepted == 0 {
                self.notify("Можно перетащить только ссылку на видео", false);
            }
        }
    }

    /// Exit handshake completion (see `Confirm::Exit` in `apply_confirm`)
    /// and the window-close interception.
    pub(super) fn handle_exit(&mut self, ui: &mut egui::Ui) {
        // Exit handshake (see `Confirm::Exit` in `apply_confirm`): once the
        // background thread has killed the workers and waited for the
        // history save, request the window close – the command is sent from
        // the UI thread (where egui expects it); the wait itself never
        // blocks a frame. While no exit is pending this is one `None` check
        // per frame – negligible.
        if self
            .exit_wait
            .as_ref()
            .is_some_and(|done| done.load(Ordering::SeqCst))
        {
            self.exit_wait = None;
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // Window close interception: if there are active downloads – ask
        // for confirmation; while the dialog is open, the window cannot close.
        if ui.ctx().input(|i| i.viewport().close_requested()) {
            if self.confirm.is_some() {
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else {
                // Read the updater variant through the service WITHOUT a
                // clone (frame-perf pass): `with_state` takes the guard
                // INSIDE itself and drops it when the closure returns –
                // BEFORE the downloads snapshot below – so no two guards
                // are ever held across another lock (HANDOFF invariant 2:
                // never nest/hold guards over re-locking code). The
                // closure only matches on variants; it takes no other lock.
                let updater_busy = self.state.updater.with_state(|up| {
                    matches!(
                        up,
                        UpdaterState::Downloading { .. } | UpdaterState::Installing
                    )
                });
                let any_active = {
                    // Snapshot via the service (its map guard is released
                    // before the row locks below – the same
                    // downloads→row direction as the lock-order rule in
                    // updater\mod.rs).
                    self.state.downloads.snapshot().iter().any(|h| {
                        let s = h.state.lock().status;
                        s.is_active() || s == Status::Paused
                    })
                } || updater_busy;
                if any_active {
                    self.confirm = Some(super::dialogs::Confirm::Exit);
                    self.ctx
                        .send_viewport_cmd(egui::ViewportCommand::CancelClose);
                } else {
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }
}
