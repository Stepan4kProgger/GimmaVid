use crate::config::Config;
use crate::download::download_with_retry;
use crate::install::atomic_install;
use crate::ui::{run_update_ui, UiEvent, UpdateOutcome};
use crate::version::{
    fetch_remote_version, load_local_versions, needs_update, save_local_versions, Versions,
    UNKNOWN_VERSION,
};
use anyhow::{Context, Result};
use reqwest::blocking::Client;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::Duration;

// The reqwest blocking client has no per-read timeout — a stalled connection
// is bounded by the overall TOTAL_TIMEOUT (the request fails, retry repeats the attempt).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(1800);

/// Launches the update UI. Returns `(outcome, message)`.
/// Launching the main app is NOT done here — that's `main.rs`'s job.
pub fn run_with_ui(config: &Config) -> Result<(UpdateOutcome, String)> {
    let (tx, rx) = mpsc::channel::<UiEvent>();
    let cancel = Arc::new(AtomicBool::new(false));

    let config_clone = config.clone();
    let tx_clone = tx.clone();
    let cancel_clone = cancel.clone();

    std::thread::spawn(move || {
        let result = update_inner(&config_clone, &tx_clone, &cancel_clone);
        let _ = tx_clone.send(UiEvent::Done {
            success: result.is_ok(),
            message: match result {
                Ok(()) => "Готово".into(),
                Err(e) => format!("{e:#}"),
            },
        });
    });

    run_update_ui(rx, cancel, config.application_path.exists())
}

fn update_inner(config: &Config, tx: &Sender<UiEvent>, cancel: &AtomicBool) -> Result<()> {
    let client = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .user_agent("launcher")
        .build()
        .context("не удалось создать HTTP-клиент")?;

    let app_name = config
        .application_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "приложение".into());

    send_status(tx, "Проверка обновлений");
    let (app_v, yt_v, qjs_v) = fetch_versions_parallel(
        &client,
        &config.app_url,
        &config.yt_dlp_url,
        &config.qjs_url,
        cancel,
    );
    let remote = Versions {
        app_version: Some(app_v),
        yt_dlp_version: Some(yt_v),
        qjs_version: Some(qjs_v),
    };
    tracing::info!(
        "Remote: app={:?} yt-dlp={:?} qjs={:?}",
        remote.app_version,
        remote.yt_dlp_version,
        remote.qjs_version
    );

    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("обновление отменено");
    }

    send_status(tx, "Проверка локальных версий");
    let local = load_local_versions(&config.versions_path);

    let (need_app, need_yt_dlp, need_qjs) = match &local {
        None => {
            tracing::info!("versions.cfg not found — полная переустановка");
            (true, true, true)
        }
        Some(l) => {
            let app_needs = !config.application_path.exists()
                || needs_update(l.app_version.as_deref(), remote.app_version.as_deref());
            let yt_needs = !config.yt_dlp_path.exists()
                || needs_update(
                    l.yt_dlp_version.as_deref(),
                    remote.yt_dlp_version.as_deref(),
                );
            // qjs_version None (old versions.cfg without the key) or
            // "unknown" locally -> needs_update returns true -> download.
            let qjs_needs = !config.qjs_path.exists()
                || needs_update(l.qjs_version.as_deref(), remote.qjs_version.as_deref());
            (app_needs, yt_needs, qjs_needs)
        }
    };

    if !need_app && !need_yt_dlp && !need_qjs {
        send_status(tx, "Обновления не требуются");
        tracing::info!("Все файлы актуальны");
        return Ok(());
    }

    let app_tmp = with_suffix(&config.application_path, ".tmp");
    let yt_tmp = with_suffix(&config.yt_dlp_path, ".tmp");
    let qjs_tmp = with_suffix(&config.qjs_path, ".tmp");

    if need_app {
        let msg = format!("Загрузка {app_name}");
        send_status(tx, &msg);
        let tx2 = tx.clone();
        let progress_msg = msg.clone();
        download_with_retry(
            &client,
            &config.app_url,
            &app_tmp,
            &app_name,
            cancel,
            move |p| {
                let _ = tx2.send(UiEvent::Progress {
                    percent: p.percent,
                    message: progress_msg.clone(),
                    downloaded: p.downloaded,
                    total: p.total,
                });
            },
        )
        .context(format!("скачивание {app_name}"))?;
    }
    if need_yt_dlp {
        send_status(tx, "Загрузка yt-dlp.exe");
        let tx2 = tx.clone();
        download_with_retry(
            &client,
            &config.yt_dlp_url,
            &yt_tmp,
            "yt-dlp.exe",
            cancel,
            move |p| {
                let _ = tx2.send(UiEvent::Progress {
                    percent: p.percent,
                    message: "Загрузка yt-dlp.exe".into(),
                    downloaded: p.downloaded,
                    total: p.total,
                });
            },
        )
        .context("скачивание yt-dlp.exe")?;
    }
    if need_qjs {
        send_status(tx, "Загрузка qjs.exe");
        let tx2 = tx.clone();
        download_with_retry(
            &client,
            &config.qjs_url,
            &qjs_tmp,
            "qjs.exe",
            cancel,
            move |p| {
                let _ = tx2.send(UiEvent::Progress {
                    percent: p.percent,
                    message: "Загрузка qjs.exe".into(),
                    downloaded: p.downloaded,
                    total: p.total,
                });
            },
        )
        .context("скачивание qjs.exe")?;
    }

    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("обновление отменено");
    }

    send_status(tx, "Установка обновлений");
    atomic_install(
        &app_tmp,
        &config.application_path,
        need_app,
        &yt_tmp,
        &config.yt_dlp_path,
        need_yt_dlp,
        &qjs_tmp,
        &config.qjs_path,
        need_qjs,
    )?;

    save_local_versions(&config.versions_path, &remote)?;
    send_status(tx, "Готово");
    Ok(())
}

/// Queries the GitHub API in parallel in three threads; `cancel`
/// interrupts the wait between attempts, not only after all retries.
fn fetch_versions_parallel(
    client: &Client,
    app_url: &str,
    yt_url: &str,
    qjs_url: &str,
    cancel: &AtomicBool,
) -> (String, String, String) {
    std::thread::scope(|scope| {
        let client_a = client.clone();
        let handle = scope.spawn(move || fetch_remote_version(&client_a, app_url, cancel));
        let client_q = client.clone();
        let qjs_handle = scope.spawn(move || fetch_remote_version(&client_q, qjs_url, cancel));
        let yt_v = fetch_remote_version(client, yt_url, cancel);
        let app_v = handle
            .join()
            .unwrap_or_else(|_| UNKNOWN_VERSION.to_string());
        let qjs_v = qjs_handle
            .join()
            .unwrap_or_else(|_| UNKNOWN_VERSION.to_string());
        (app_v, yt_v, qjs_v)
    })
}

fn send_status(tx: &Sender<UiEvent>, msg: &str) {
    let _ = tx.send(UiEvent::Status(msg.into()));
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{}{}", name, suffix))
}
