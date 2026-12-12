#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod download;
mod install;
mod launcher;
mod lock;
mod ui;
mod update;
mod version;

use anyhow::Result;
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // Without a TLS provider the launcher doesn't work: show the error and exit.
    if let Err(e) = rustls::crypto::ring::default_provider().install_default() {
        let msg = format!("Не удалось инициализировать TLS-провайдер rustls: {e:?}");
        tracing::error!("{msg}");
        show_error_dialog(&msg);
        return Err(anyhow::anyhow!(msg));
    }

    match run() {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::error!("Fatal: {e:#}");
            show_error_dialog(&format!("{e:#}"));
            Err(e)
        }
    }
}

fn run() -> Result<()> {
    let config = config::Config::load()?;
    tracing::info!("Home: {}", config.home.display());
    tracing::info!("Application: {}", config.application_path.display());

    // Two locks: our own lock and the legacy Java-updater lock (transitional period).
    let _instance_lock = lock::InstanceLock::acquire(
        &config.lock_path(),
        "Другой экземпляр лаунчера уже запущен",
    )?;
    let _updater_lock = lock::InstanceLock::acquire(
        &config.legacy_lock_path(),
        "Обновление уже выполняется другим процессом (Java-апдейтер)",
    )?;

    // The update window itself now offers the fallback launch ("Запустить
    // установленную версию") on its error screen — no extra dialog here.
    let (outcome, update_msg) = update::run_with_ui(&config)?;
    match outcome {
        ui::UpdateOutcome::Success => {
            tracing::info!("=== ЗАПУСК ОСНОВНОГО ПРИЛОЖЕНИЯ ===");
            launcher::launch(&config.application_path)?;
        }
        ui::UpdateOutcome::LaunchInstalled => {
            if !config.application_path.exists() {
                anyhow::bail!(
                    "Обновление не удалось: {}\n\
                     Приложение отсутствует — запуск невозможен.",
                    update_msg
                );
            }
            tracing::info!("=== ЗАПУСК УСТАНОВЛЕННОЙ ВЕРСИИ (fallback) ===");
            launcher::launch(&config.application_path)?;
            tracing::info!("Приложение запущено (fallback)");
        }
        ui::UpdateOutcome::Aborted => {
            tracing::error!("Запуск отменён пользователем; обновление: {}", update_msg);
            anyhow::bail!("Запуск отменён пользователем");
        }
    }
    tracing::info!("Основное приложение запущено | Завершаем работу лаунчера");
    Ok(())
}

fn show_error_dialog(msg: &str) {
    rfd::MessageDialog::new()
        .set_title("Ошибка лаунчера")
        .set_description(msg)
        .set_level(rfd::MessageLevel::Error)
        .show();
}
