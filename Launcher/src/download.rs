use anyhow::{anyhow, Result};
use reqwest::blocking::Client;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_ATTEMPTS: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub percent: u8,
    pub downloaded: u64,
    pub total: u64,
}

/// Removes the `.tmp` file on scope exit unless it was disarmed.
/// Covers all error paths: read, write, flush, size check.
struct TempGuard<'a> {
    path: &'a Path,
    armed: bool,
}

impl<'a> TempGuard<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TempGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.path);
        }
    }
}

pub fn download_with_retry<F>(
    client: &Client,
    url: &str,
    dest: &Path,
    filename: &str,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<()>
where
    F: FnMut(DownloadProgress),
{
    for attempt in 1..=MAX_ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("скачивание отменено"));
        }
        tracing::info!("Download {} attempt {}/{}", filename, attempt, MAX_ATTEMPTS);
        match download(client, url, dest, filename, cancel, &mut on_progress) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < MAX_ATTEMPTS => {
                tracing::warn!("Download failed ({}), retrying in {:?}", e, RETRY_DELAY);
                // Sleep in small slices so the cancel flag takes effect immediately.
                let deadline = Instant::now() + RETRY_DELAY;
                while Instant::now() < deadline {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(anyhow!("скачивание отменено"));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

fn download<F>(
    client: &Client,
    url: &str,
    dest: &Path,
    filename: &str,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<()>
where
    F: FnMut(DownloadProgress),
{
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let guard = TempGuard::new(dest);

    let mut resp = client.get(url).send()?;
    if !resp.status().is_success() {
        return Err(anyhow!("Сервер вернул ошибку HTTP {}", resp.status()));
    }
    let total = resp.content_length().unwrap_or(0);
    let mut file = std::fs::File::create(dest)?;
    let mut downloaded: u64 = 0;
    let mut last_pct: i64 = -1;
    let mut buf = [0u8; 64 * 1024];

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("скачивание отменено"));
        }
        let n = match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(e.into()),
        };
        file.write_all(&buf[..n])?;
        downloaded += n as u64;
        if total > 0 {
            let pct = (downloaded * 100 / total) as i64;
            if pct != last_pct {
                last_pct = pct;
                on_progress(DownloadProgress {
                    percent: pct as u8,
                    downloaded,
                    total,
                });
            }
        }
    }
    file.flush()?;
    drop(file);

    if total > 0 && downloaded != total {
        return Err(anyhow!(
            "скачанный файл повреждён: {} — размер не совпал (ожидалось {}, получено {})",
            filename,
            total,
            downloaded
        ));
    }

    guard.disarm();
    on_progress(DownloadProgress {
        percent: 100,
        downloaded,
        total: downloaded,
    });
    Ok(())
}
