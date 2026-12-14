use crate::history::History;
use chrono::{DateTime, Local};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
};
use uuid::Uuid;

use crate::{config::Config, filename, format::FormatSelection, info::VideoInfo};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Analyzing,
    Downloading,
    DownloadingCombined,
    DownloadingVideo,
    DownloadingAudio,
    Merging,
    Finalizing,
    Completed,
    Paused,
    Cancelled,
    Error,
}

impl Status {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Error)
    }
    pub fn is_active(self) -> bool {
        !self.is_terminal() && self != Self::Paused
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Analyzing => "Анализ…",
            Self::Downloading | Self::DownloadingCombined | Self::DownloadingVideo => {
                "Скачивается…"
            }
            Self::DownloadingAudio => "Скачивание аудио…",
            Self::Merging => "Объединение…",
            Self::Finalizing => "Завершение…",
            Self::Completed => "Готово",
            Self::Paused => "Приостановлено",
            Self::Cancelled => "Отменено",
            Self::Error => "Ошибка",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Resumable {
    pub video_info: VideoInfo,
    pub formats: FormatSelection,
    #[serde(default)]
    pub cookies_raw: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DownloadState {
    pub id: Uuid,
    pub url: String,
    pub filename: Option<String>,
    pub directory: PathBuf,
    pub status: Status,
    pub progress: u8,
    pub current_stage: u8,
    pub total_stages: u8,
    pub started_at: DateTime<Local>,
    pub ended_at: Option<DateTime<Local>>,
    pub error: Option<String>,
    pub resumable: Option<Resumable>,
    /// Cookies are kept in memory only (not serialized to disk) — so that
    /// "Retry" works with the same cookies without exposing them in the JSON history.
    #[serde(default, skip)]
    pub cookies: Option<String>,
    /// yt-dlp output tail for this download (for the "Log" tab in advanced
    /// settings). Memory only, never written to disk.
    #[serde(default, skip)]
    pub log_tail: std::collections::VecDeque<String>,
    /// Speed (bytes/s), ETA (seconds) and total file size — updated by the
    /// `[download] …` line parser in `download.rs`. Memory only: in the
    /// history of finished downloads these values are meaningless.
    #[serde(default, skip)]
    pub speed_bps: Option<f64>,
    #[serde(default, skip)]
    pub eta_secs: Option<u32>,
    #[serde(default, skip)]
    pub total_bytes: Option<u64>,
}

pub struct DownloadHandle {
    pub id: Uuid,
    pub state: Mutex<DownloadState>,
    pub cancel: AtomicBool,
    pub pause: AtomicBool,
    pub pid: AtomicU32,
}

impl DownloadHandle {
    pub fn new(url: String, directory: PathBuf) -> Self {
        Self {
            id: Uuid::new_v4(),
            state: Mutex::new(DownloadState {
                id: Uuid::nil(),
                url,
                filename: None,
                directory,
                status: Status::Analyzing,
                progress: 0,
                current_stage: 1,
                total_stages: 0,
                started_at: Local::now(),
                ended_at: None,
                error: None,
                resumable: None,
                cookies: None,
                log_tail: std::collections::VecDeque::new(),
                speed_bps: None,
                eta_secs: None,
                total_bytes: None,
            }),
            cancel: AtomicBool::new(false),
            pause: AtomicBool::new(false),
            pid: AtomicU32::new(0),
        }
    }

    pub fn snapshot(&self) -> DownloadState {
        self.state.lock().clone()
    }

    pub fn set_status(&self, status: Status, stage: u8, total: u8) {
        let mut s = self.state.lock();
        s.status = status;
        s.current_stage = stage;
        s.total_stages = total;
        s.progress = 0;
        // Reset speed/ETA/size: they belonged to the previous download phase
        // and should accumulate again.
        s.speed_bps = None;
        s.eta_secs = None;
        s.total_bytes = None;
    }
}

pub struct AppState {
    pub config: RwLock<Config>,
    pub downloads: Mutex<HashMap<Uuid, Arc<DownloadHandle>>>,
    pub history: Mutex<History>,
    pub yt_dlp_version: Mutex<Option<String>>,
    pub ffmpeg_version: Mutex<Option<String>>,
    pub js_runtime_version: Mutex<Option<String>>,
    /// Some("127.0.0.1:PORT") if the local server for the extension is running.
    pub extension_server: Mutex<Option<String>>,
    /// Time of the last request from the extension with cookies (for the
    /// "Cookies received: yes/no" indicator in advanced settings).
    pub extension_cookies: Mutex<Option<DateTime<Local>>>,
    /// Stop flag for the extension server (so it can be stopped/restarted
    /// from "Advanced settings" without restarting the application).
    pub extension_server_stop: Mutex<Option<Arc<AtomicBool>>>,
    /// Backend event queue for UI toasts: workers (downloads, extension
    /// server, version check) push events here, the UI drains the queue when
    /// rendering. On overflow the oldest events are dropped.
    pub notify_queue: Mutex<VecDeque<(String, bool)>>,
}

/// Maximum notification queue size (oldest are evicted).
const NOTIFY_QUEUE_CAP: usize = 10;

impl AppState {
    pub fn new(config: Config, history: History) -> Self {
        Self {
            config: RwLock::new(config),
            downloads: Mutex::new(HashMap::new()),
            history: Mutex::new(history),
            yt_dlp_version: Mutex::new(None),
            ffmpeg_version: Mutex::new(None),
            js_runtime_version: Mutex::new(None),
            extension_server: Mutex::new(None),
            extension_cookies: Mutex::new(None),
            extension_server_stop: Mutex::new(None),
            notify_queue: Mutex::new(VecDeque::new()),
        }
    }

    /// Put an event into the toast queue (called from workers; the UI picks
    /// events up when rendering). `ok` — success (green) or error (red).
    pub fn notify(&self, msg: impl Into<String>, ok: bool) {
        let mut q = self.notify_queue.lock();
        if q.len() >= NOTIFY_QUEUE_CAP {
            q.pop_front();
        }
        q.push_back((msg.into(), ok));
    }

    pub fn finish_terminal(&self, handle: &DownloadHandle, status: Status, error: Option<String>) {
        let err_desc = error.clone();
        {
            let mut s = handle.state.lock();
            if s.status.is_terminal() {
                return;
            }
            s.status = status;
            s.error = error;
            s.ended_at = Some(Local::now());
            if status == Status::Completed {
                s.progress = 100;
                s.resumable = None;
            }
        }
        let mut snap = handle.snapshot();
        snap.resumable = None; // don't bloat the history
        // Toast name — captured before the snapshot moves into history.
        let toast_name = snap
            .filename
            .clone()
            .unwrap_or_else(|| snap.url.clone());
        {
            let mut h = self.history.lock();
            h.items.push(snap);
            let _ = h.save();
        }
        self.downloads.lock().remove(&handle.id);
        match status {
            Status::Completed => {
                self.notify(format!("Загрузка завершена: {toast_name}"), true);
                crate::logging::note(format!("загрузка завершена успешно: {}", handle.id))
            }
            Status::Error => {
                self.notify(
                    format!("Загрузка завершилась с ошибкой: {toast_name}"),
                    false,
                );
                crate::logging::note(format!("загрузка завершилась ошибкой: {}: {}", handle.id, err_desc.as_deref().unwrap_or("?")))
            }
            Status::Cancelled => {
                crate::logging::note(format!("загрузка отменена: {}", handle.id))
            }
            _ => {}
        }

        if status == Status::Cancelled || status == Status::Completed {
            // Delete temp files in the folder the download went to (not the
            // current config — the folder could have been changed mid-download).
            let dir = handle.state.lock().directory.clone();
            let prefix = format!(".ytdlp-{}", handle.id);
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with(&prefix) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
    }
}

pub fn final_filename(
    info: &VideoInfo,
    formats: &FormatSelection,
    cfg: &Config,
) -> (String, PathBuf) {
    let ext = crate::filename::extension_for(
        formats.video_format.as_ref().and_then(|f| f.ext.as_deref()),
        true,
    );
    let base = filename::sanitize(
        info.title.as_deref().unwrap_or("video"),
        cfg.max_filename_len,
    );
    let path = filename::unique_path(&cfg.directory, &base, &ext);
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    (name, path)
}

pub fn reset_flags(h: &DownloadHandle) {
    h.cancel.store(false, Ordering::SeqCst);
    h.pause.store(false, Ordering::SeqCst);
    h.pid.store(0, Ordering::SeqCst);
}
