use anyhow::{Result, anyhow};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::retry::{RetryError, retry_with_cancel};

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
    client: &ureq::Agent,
    url: &str,
    dest: &Path,
    filename: &str,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<()>
where
    F: FnMut(DownloadProgress),
{
    // Shared retry loop (plan Area 3): attempt counting, the 5 s retry
    // delay and the cancel-honouring sleep slices all live in
    // `retry::retry_with_cancel`; the log lines stay identical.
    match retry_with_cancel(
        MAX_ATTEMPTS,
        RETRY_DELAY,
        cancel,
        |attempt| {
            tracing::info!("Download {} attempt {}/{}", filename, attempt, MAX_ATTEMPTS);
            download(client, url, dest, filename, cancel, &mut on_progress)
        },
        |e, _attempt| {
            tracing::warn!("Download failed ({}), retrying in {:?}", e, RETRY_DELAY);
        },
    ) {
        Ok(()) => Ok(()),
        Err(RetryError::Cancelled) => Err(anyhow!("Скачивание отменено")),
        Err(RetryError::Failed(e)) => Err(e),
    }
}

fn download<F>(
    client: &ureq::Agent,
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

    let resp = client.get(url).call()?;
    if !resp.status().is_success() {
        return Err(anyhow!("Сервер вернул ошибку HTTP {}", resp.status()));
    }
    let total = resp.body().content_length().unwrap_or(0);
    let mut file = std::fs::File::create(dest)?;
    let mut downloaded: u64 = 0;
    let mut last_pct: i64 = -1;
    let mut buf = [0u8; 64 * 1024];
    // Owned reader over the response body: same `Read` shape the reqwest
    // response had; a truncated body (Content-Length set but the connection
    // closes early) surfaces as an io error and retries, as before.
    let mut reader = resp.into_body().into_reader();

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("Скачивание отменено"));
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(e.into()),
        };
        file.write_all(&buf[..n])?;
        downloaded += n as u64;
        // checked_*: one guard covers both a zero total and the
        // multiplication overflow (clippy manual_checked_divide).
        if let Some(pct) = downloaded
            .checked_mul(100)
            .and_then(|v| v.checked_div(total))
        {
            let pct = pct as i64;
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
            "Скачанный файл повреждён: {} – размер не совпал (ожидалось {}, получено {})",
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
