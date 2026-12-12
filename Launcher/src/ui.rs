use anyhow::{anyhow, Result};
use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How the update window session ended (read by main after the window closes).
#[derive(Clone)]
pub enum UpdateOutcome {
    /// Update succeeded — launch the freshly installed app.
    Success,
    /// Update failed, but the user chose to launch the installed version.
    LaunchInstalled,
    /// The user closed the window without choosing to launch.
    Aborted,
}

pub enum UiEvent {
    Status(String),
    Progress {
        percent: u8,
        message: String,
        downloaded: u64,
        total: u64,
    },
    Done {
        success: bool,
        message: String,
    },
}

#[derive(Default)]
struct UpdateState {
    percent: u8,
    base_message: String,
    downloaded: u64,
    total: u64,
    done: bool,
    success: bool,
}

pub struct UpdateApp {
    state: Arc<Mutex<UpdateState>>,
    rx: Receiver<UiEvent>,
    /// Written once when the window is about to close; main reads it after run_native.
    finished: Arc<Mutex<Option<(UpdateOutcome, String)>>>,
    dots: Arc<Mutex<usize>>,
    last_dots_tick: Arc<Mutex<Instant>>,
    cancel: Arc<AtomicBool>,
    confirm_cancel_open: bool,
    closing: bool,
    /// Whether the installed app exe exists — gates the fallback launch button.
    app_exists: bool,
    /// User pressed "Запустить установленную версию" on the error screen.
    user_wants_launch: bool,
    /// User pressed "Закрыть" on the error screen.
    user_closed: bool,
    /// While set (and in the future), the "Копировать" button shows
    /// "Скопировано" as click feedback.
    copy_feedback_until: Option<Instant>,
}

impl UpdateApp {
    fn new(
        rx: Receiver<UiEvent>,
        finished: Arc<Mutex<Option<(UpdateOutcome, String)>>>,
        cancel: Arc<AtomicBool>,
        app_exists: bool,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(UpdateState {
                base_message: "Инициализация".into(),
                ..Default::default()
            })),
            rx,
            finished,
            dots: Arc::new(Mutex::new(0)),
            last_dots_tick: Arc::new(Mutex::new(Instant::now())),
            cancel,
            confirm_cancel_open: false,
            closing: false,
            app_exists,
            user_wants_launch: false,
            user_closed: false,
            copy_feedback_until: None,
        }
    }

    fn format_size(bytes: u64) -> String {
        const KB: f64 = 1024.0;
        const MB: f64 = KB * 1024.0;
        let b = bytes as f64;
        if b >= MB {
            format!("{:.1} MB", b / MB)
        } else if b >= KB {
            format!("{:.1} KB", b / KB)
        } else {
            format!("{} B", bytes)
        }
    }

    fn current_dots(&self) -> String {
        let n = *self.dots.lock().unwrap();
        ".".repeat(n)
    }

    fn tick_dots(&self) {
        let mut last = self.last_dots_tick.lock().unwrap();
        if last.elapsed() >= Duration::from_millis(500) {
            let mut d = self.dots.lock().unwrap();
            *d = (*d + 1) % 4;
            *last = Instant::now();
        }
    }
}

impl eframe::App for UpdateApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Clone the Context to break the immutable borrow of `ui`.
        let ctx = ui.ctx().clone();

        loop {
            match self.rx.try_recv() {
                Ok(UiEvent::Status(m)) => {
                    let mut s = self.state.lock().unwrap();
                    s.base_message = m;
                }
                Ok(UiEvent::Progress {
                    percent,
                    message,
                    downloaded,
                    total,
                }) => {
                    let mut s = self.state.lock().unwrap();
                    s.percent = percent;
                    s.base_message = message;
                    s.downloaded = downloaded;
                    s.total = total;
                }
                Ok(UiEvent::Done { success, message }) => {
                    let mut s = self.state.lock().unwrap();
                    s.done = true;
                    s.success = success;
                    s.base_message = message;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let mut s = self.state.lock().unwrap();
                    if !s.done {
                        s.done = true;
                        s.success = false;
                        s.base_message = "Процесс обновления аварийно завершился".into();
                    }
                    break;
                }
            }
        }

        let (done, success, base_message, percent, downloaded, total) = {
            let s = self.state.lock().unwrap();
            (
                s.done,
                s.success,
                s.base_message.clone(),
                s.percent,
                s.downloaded,
                s.total,
            )
        };
        // If the worker managed to finish — the cancel dialog is no longer needed.
        if done {
            self.confirm_cancel_open = false;
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            if !done {
                // Don't let the window close while work is running
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                // Ask for confirmation only once, and only if we're not already cancelling
                if !self.closing && !self.confirm_cancel_open {
                    self.confirm_cancel_open = true;
                }
            } else if !success {
                // X on the error screen: record the outcome so the error text
                // is not lost (the success path writes its own outcome below).
                let mut f = self.finished.lock().unwrap();
                if f.is_none() {
                    *f = Some((UpdateOutcome::Aborted, base_message.clone()));
                }
            }
        }

        self.tick_dots();

        let dots = self.current_dots();
        let display_message = if done || success {
            base_message.clone()
        } else {
            format!("{}{}", base_message, dots)
        };

        if self.confirm_cancel_open {
            egui::Window::new("Прервать загрузку?")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(&ctx, |ui| {
                    ui.label("Загрузка ещё не завершена.");
                    ui.label("Прервать и выйти?");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Да, прервать").clicked() {
                            self.cancel.store(true, Ordering::Relaxed);
                            self.confirm_cancel_open = false;
                            self.closing = true;
                            let mut s = self.state.lock().unwrap();
                            s.base_message = "Отмена…".into();
                        }
                        if ui.button("Продолжить загрузку").clicked() {
                            self.confirm_cancel_open = false;
                        }
                    });
                });
        }

        egui::CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(20.0);
                if done && !success && !self.closing {
                    ui.colored_label(egui::Color32::RED, "Ошибка обновления");
                    ui.add_space(8.0);
                    // Full technical text, scrollable — the window is short.
                    egui::ScrollArea::vertical()
                        .max_height(56.0)
                        .show(ui, |ui| {
                            ui.label(&base_message);
                        });
                    // "Копировать" feedback: the label flips to "Скопировано"
                    // for ~2 s; one scheduled repaint flips it back.
                    if let Some(until) = self.copy_feedback_until {
                        match until.checked_duration_since(Instant::now()) {
                            Some(left) => ctx.request_repaint_after(left),
                            None => self.copy_feedback_until = None,
                        }
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if self.app_exists
                            && ui
                                .button("Запустить установленную версию")
                                .clicked()
                        {
                            self.user_wants_launch = true;
                        }
                        let copy_label = if self.copy_feedback_until.is_some() {
                            "Скопировано"
                        } else {
                            "Копировать"
                        };
                        if ui.button(copy_label).on_hover_text(
                            "Скопировать текст ошибки в буфер обмена (для поддержки)",
                        ).clicked()
                        {
                            // arboard directly — ctx.copy_text() does NOT reach the
                            // OS clipboard here (eframe without the "clipboard" feature).
                            match arboard::Clipboard::new()
                                .and_then(|mut cb| cb.set_text(base_message.clone()))
                            {
                                Ok(()) => {
                                    tracing::info!("Текст ошибки скопирован в буфер обмена");
                                    self.copy_feedback_until =
                                        Some(Instant::now() + Duration::from_secs(2));
                                }
                                Err(e) => {
                                    tracing::error!("Не удалось скопировать текст ошибки: {e}");
                                }
                            }
                        }
                        if ui.button("Закрыть").clicked() {
                            self.user_closed = true;
                        }
                    });
                } else {
                    ui.heading("Обновление");
                    ui.add_space(10.0);
                    ui.label(&display_message);
                    ui.add_space(4.0);
                    if total > 0 {
                        ui.label(format!(
                            "{} / {}",
                            Self::format_size(downloaded),
                            Self::format_size(total)
                        ));
                    }
                    ui.add_space(8.0);
                    ui.add(
                        egui::ProgressBar::new(percent as f32 / 100.0)
                            .show_percentage()
                            .desired_width(340.0),
                    );
                }
            });
        });

        if done && (success || self.closing || self.user_wants_launch || self.user_closed) {
            let outcome = if success {
                UpdateOutcome::Success
            } else if self.user_wants_launch {
                UpdateOutcome::LaunchInstalled
            } else {
                UpdateOutcome::Aborted
            };
            let mut f = self.finished.lock().unwrap();
            if f.is_none() {
                *f = Some((outcome, base_message.clone()));
            }
            drop(f);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if !done {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Window/taskbar icon: 256x256 PNG embedded from resources/icon.png
/// (lossless downscale of the master GimmaVidIcon.png). eframe applies it
/// at runtime on Windows (big + small icon); an invalid/missing asset falls
/// back to the default egui icon instead of crashing the startup.
fn app_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../resources/icon.png"))
        .unwrap_or_default()
}

pub fn run_update_ui(
    rx: Receiver<UiEvent>,
    cancel: Arc<AtomicBool>,
    app_exists: bool,
) -> Result<(UpdateOutcome, String)> {
    let finished = Arc::new(Mutex::new(None));
    let finished_clone = finished.clone();

    let mut wgpu_options = eframe::egui_wgpu::WgpuConfiguration::default();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(create_new) = &mut wgpu_options.wgpu_setup {
        create_new.instance_descriptor.backends =
            eframe::wgpu::Backends::from_env().unwrap_or(eframe::wgpu::Backends::DX12);
    }

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([460.0, 190.0])
            .with_resizable(false)
            .with_title("Обновление")
            .with_icon(app_icon()),
        wgpu_options,
        ..Default::default()
    };

    eframe::run_native(
        "Launcher",
        options,
        Box::new(move |_cc| Ok(Box::new(UpdateApp::new(
            rx,
            finished_clone,
            cancel,
            app_exists,
        )))),
    )
    .map_err(|e| anyhow!("ошибка интерфейса: {}", e))?;

    let result = finished.lock().unwrap().clone();
    Ok(result.unwrap_or_else(|| {
        (UpdateOutcome::Aborted, "Обновление прервано".into())
    }))
}
