use anyhow::{Context, Result};
use std::path::Path;

pub fn atomic_install(
    app_tmp: &Path,
    app_dest: &Path,
    need_app: bool,
    yt_dlp_tmp: &Path,
    yt_dlp_dest: &Path,
    need_yt_dlp: bool,
    qjs_tmp: &Path,
    qjs_dest: &Path,
    need_qjs: bool,
) -> Result<()> {
    if need_app {
        replace(app_tmp, app_dest)
            .with_context(|| format!("установка {}", app_dest.display()))?;
        tracing::info!("installed {}", app_dest.display());
    }
    if need_yt_dlp {
        replace(yt_dlp_tmp, yt_dlp_dest)
            .with_context(|| format!("установка {}", yt_dlp_dest.display()))?;
        tracing::info!("installed {}", yt_dlp_dest.display());
    }
    if need_qjs {
        replace(qjs_tmp, qjs_dest)
            .with_context(|| format!("установка {}", qjs_dest.display()))?;
        tracing::info!("installed {}", qjs_dest.display());
    }
    Ok(())
}

fn replace(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::rename(src, dest) {
        Ok(()) => Ok(()),
        // 32 = ERROR_SHARING_VIOLATION — target file is busy; copy is the fallback path.
        Err(e) if e.raw_os_error() == Some(32) => {
            std::fs::copy(src, dest)?;
            let _ = std::fs::remove_file(src);
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}
