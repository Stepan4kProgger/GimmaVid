#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod cookies;
mod diagnostics;
mod download;
mod filename;
mod format;
mod history;
mod http_serve;
mod info;
mod logging;
mod process;
mod server;
mod state;
mod theme;
mod ui;
mod updater;
mod util;
mod video_server;

use std::sync::Arc;
use tracing_subscriber::{EnvFilter, layer::Layer, layer::SubscriberExt, util::SubscriberInitExt};

use crate::{config::Config, history::History, state::AppState};

fn main() -> anyhow::Result<()> {
    // Console fmt output + an in-memory ring buffer for the "Log" tab in
    // Advanced settings. Both layers share one filter: otherwise the log
    // buffer would see everything, including TRACE spam from the graphics
    // backend on every mouse movement.
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        .add_directive("wgpu=off".parse().expect("валидный tracing-директив"))
        .add_directive("naga=off".parse().expect("валидный tracing-директив"));
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(filter.clone()))
        .with(logging::MemoryLayer.with_filter(filter))
        .init();

    // WebView runtime for the video viewer (egui_webview). Created right
    // after the logging init, per the crate's contract; cheap without CEF –
    // it starts no engine,
    // process or thread until the first webview is created. Must stay alive
    // until `run_native` returns (hence the binding, kept to the end of main).
    let _webview_runtime = egui_webview::Runtime::new();

    // Environment setup (see `setup_env` for the invariant references).
    // Called at this EXACT point in the startup sequence: after the WebView
    // runtime is created, before `log_process_context`, the instance lock,
    // config load and `run_native`. Do not reorder.
    setup_env();

    diagnostics::log_process_context();

    // Single instance: the second copy must not touch config/history/locks.
    // The lock is held until the process exits (released automatically, even
    // on a crash). On failure the user gets a dialog instead of a silent exit.
    let _instance_lock = match updater::acquire_instance_lock() {
        Ok(l) => l,
        // Plan item B13: «уже запущена» describes ONLY the busy case; an
        // I/O failure (read-only `bin\`, permissions) gets its own honest
        // text instead of a wrong diagnosis.
        Err(updater::InstanceLockError::Busy) => {
            tracing::warn!("single-instance lock busy: another copy is running");
            rfd::MessageDialog::new()
                .set_title("GimmaVid")
                .set_description("Программа уже запущена")
                .set_level(rfd::MessageLevel::Error)
                .show();
            return Ok(());
        }
        Err(updater::InstanceLockError::Other(e)) => {
            tracing::warn!("single-instance lock failed: {e}");
            rfd::MessageDialog::new()
                .set_title("GimmaVid")
                .set_description(
                    "Не удалось создать файл блокировки в папке программы. Проверьте, что папка программы доступна для записи.",
                )
                .set_level(rfd::MessageLevel::Error)
                .show();
            return Ok(());
        }
    };

    // Move config/history from the working folder to %APPDATA% (one-time).
    config::migrate_legacy_files();
    // Plan A1: sweep stale analysis dumps (`bin\info-*.json`) of runs that
    // died before cleanup – no download can be in flight at startup.
    download::sweep_stale_info_files();
    // Plan B15: same discipline for atomic-write tmp files of crashed
    // runs (`.{history|config}.<pid>.<seq>.tmp`) – the instance lock is
    // held, no write can be in flight yet.
    util::sweep_stale_tmp(&config::history_path());
    util::sweep_stale_tmp(&config::config_path());

    let cfg = Config::load();
    let history = if cfg.clear_history_on_startup {
        // Plan item B11: the old file is about to be discarded anyway –
        // loading and parsing it just to throw it away is wasted work
        // (history can hold thousands of rows). Start from an empty
        // history and write it out.
        // Same silent-save class as download::delete (plan area 5): if this
        // save fails the cleared state diverges from disk and stale records
        // return on the next start – the user must see it in the log. (No
        // toast here: the UI does not exist yet.)
        let h = History::default();
        if let Err(e) = h.save() {
            tracing::warn!("не удалось сохранить историю после очистки при старте: {e}");
        }
        h
    } else {
        History::load()
    };
    let state = Arc::new(AppState::new(cfg, history));

    // Built-in updater: silent version check in the background (a dialog only
    // if something is outdated; all failures are silent – see updater/mod.rs).
    updater::spawn_update_check(Arc::clone(&state));

    // Local HTTP server for the browser extension (port as in the Java version).
    {
        let c = state.config.read();
        if c.server_enabled {
            let stop = server::start(Arc::clone(&state), c.server_port);
            state.extension_server.set_stop_flag(stop);
        }
    }

    let mut wgpu_config = eframe::egui_wgpu::WgpuConfiguration::default();

    // WebView2 pages are child windows of the app window; egui must present
    // its surface ABOVE them (a topmost DirectComposition visual), which
    // needs the DX12 backend. `apply_wgpu_configuration` sets
    // `present_above_child_windows = true` + DX12 – it replaces the manual
    // DX12-only block that used to live here (HANDOFF §0 invariant kept:
    // egui_webview's wgpu dep is default-features=false + dx12, the same
    // backend set as before).
    egui_webview::platform::win32::apply_wgpu_configuration(&mut wgpu_config);

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 820.0])
            .with_min_inner_size([960.0, 640.0])
            .with_title("GimmaVid")
            .with_icon(app_icon()),
        wgpu_options: wgpu_config,
        // Window-state persistence (eframe "persistence" feature, 2026-12-30,
        // user request): position, size and the maximized flag are saved to
        // this RON file on exit (and every 30 s) and restored on the next
        // start. Portable mode is kept – the file lives in the `bin\` data
        // folder next to config/history, NOT in %APPDATA% (eframe's default
        // location). `persist_window` stays at its default (true); egui
        // memory itself is NOT persisted (App::persist_egui_memory = false
        // in ui.rs), so the file holds only the window geometry.
        persistence_path: Some(config::bin_dir().join("window-state.ron")),
        ..Default::default()
    };

    eframe::run_native(
        "GimmaVid",
        options,
        Box::new(move |cc| Ok(Box::new(ui::App::new(cc, state)))),
    )
    .map_err(|e| anyhow::anyhow!("eframe: {e}"))
}

/// Window/taskbar icon: 256x256 PNG embedded from resources/icon.png
/// (lossless downscale of the master GimmaVidIcon.png). eframe applies it
/// at runtime on Windows (big + small icon); an invalid/missing asset falls
/// back to the default egui icon instead of crashing the startup.
fn app_icon() -> eframe::egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../resources/icon.png")).unwrap_or_default()
}

/// Process environment setup – ALL `set_var` calls of the startup live here.
///
/// Called from `main` BEFORE `eframe::run_native` (and before any child
/// process is spawned), at the exact point where the inline block used to
/// sit: right after the WebView runtime creation, before `log_process_context`.
///
/// Variables:
/// - `WEBVIEW2_USER_DATA_FOLDER` – WebView2 user data folder must live in
///   the `bin\` data folder, NOT next to the .exe (portable layout rule: the
///   app root holds only gimma-vid.exe). wry/egui_webview build the WebView2
///   environment without a WebContext, so this environment variable is the
///   only lever (verified: the EBWebView profile lands under `bin\`, never
///   next to the .exe). Invariant: HANDOFF §0.1.9.
///
/// NOTE: the TEMP/TMP redirection for yt-dlp children (HANDOFF §0.1.5, the
/// PyInstaller onefile bootloader fix) is intentionally NOT here – it is
/// per-child via `process::prepare` (`cmd.env("TEMP", ...)`), not
/// process-global, and must stay that way.
///
/// `set_var` is `unsafe` in edition 2024; safe here – single-threaded
/// startup, nothing else reads the environment concurrently.
fn setup_env() {
    unsafe {
        std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", config::bin_dir());
    }
}
