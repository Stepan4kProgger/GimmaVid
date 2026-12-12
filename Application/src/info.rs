use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, AtomicU32},
    Arc,
};

use crate::{format::VideoFormatInfo, process};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VideoInfo {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub formats: Vec<VideoFormatInfo>,
}

pub fn fetch(
    yt_dlp: &Path,
    url: &str,
    cookies: Option<&Path>,
    pid_slot: &AtomicU32,
    cancel: &AtomicBool,
) -> Result<VideoInfo> {
    let buffer = Arc::new(Mutex::new(String::new()));
    let buf = buffer.clone();
    // Keep a bounded tail of stderr lines: when yt-dlp fails, its stderr
    // carries the actual reason (bot check, unavailable video, network
    // error…) and without it the user only sees "exit code: 1".
    const ERR_TAIL_CAP: usize = 50;
    let err_tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let err_buf = err_tail.clone();
    let sink: process::LineSink = Arc::new(move |is_out, line| {
        if is_out {
            let mut g = buf.lock();
            g.push_str(line);
            g.push('\n');
        } else {
            let mut g = err_buf.lock();
            if g.len() >= ERR_TAIL_CAP {
                g.pop_front();
            }
            g.push_back(line.to_string());
        }
    });

    let (rt_key, rt_val) = crate::download::node_runtime();
    let mut cmd = std::process::Command::new(yt_dlp);
    cmd.arg(url)
        .arg(rt_key)
        .arg(rt_val)
        .args(["--remote-components", "ejs:github"])
        // Keep yt-dlp's cache next to the .exe, not in the user profile
        // (writing to ~/.cache may be denied on restricted machines).
        .arg("--cache-dir")
        .arg(crate::download::yt_dlp_cache_dir())
        .arg("--dump-json")
        .arg("--no-playlist")
        .args(["--socket-timeout", "30"]);
    if let Some(c) = cookies {
        cmd.arg("--cookies").arg(c);
    }
    // PyInstaller onefile: redirect TEMP/TMP to the app folder (see
    // process::local_temp — the bootloader may fail on the system %TEMP%).
    crate::process::local_temp(&mut cmd);

    let status = process::run_streamed(cmd, pid_slot, cancel, None, Some(sink))?;
    if !status.success() {
        // Last non-empty stderr lines — the reason yt-dlp actually failed.
        let tail: Vec<String> = {
            let g = err_tail.lock();
            // 8 lines: Python tracebacks are verbose, 5 could be almost
            // entirely traceback and hide the actual ERROR line above it.
            g.iter()
                .rev()
                .filter(|l| !l.trim().is_empty())
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        };
        if !tail.is_empty() {
            tracing::error!("yt-dlp info stderr: {}", tail.join("\n"));
        }
        if tail.is_empty() {
            anyhow::bail!("yt-dlp info exited with {status}");
        }
        anyhow::bail!("yt-dlp info exited with {status}: {}", tail.join("\n"));
    }
    let json = buffer.lock().clone();
    serde_json::from_str(&json).context("parse video info JSON")
}
