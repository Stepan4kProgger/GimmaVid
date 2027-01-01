use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32},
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

/// One entry of a detected playlist: a flat item from yt-dlp's playlist
/// listing (title + duration + URL – no formats; the entry is downloaded
/// later as its own video, through the regular worker pool).
#[derive(Clone, Debug)]
pub struct PlaylistEntry {
    /// Entry title; `None` when yt-dlp reported none (the UI shows a
    /// placeholder).
    pub title: Option<String>,
    /// Duration in seconds; `None` for live entries and listings without
    /// a duration.
    pub duration: Option<u32>,
    /// Full URL of the entry (watch page etc.) – the download input.
    pub url: String,
}

/// The analysis result: either a single video or a playlist.
pub enum FetchOutcome {
    /// A single video: the parsed info plus the path of the raw dump saved
    /// for the download phase (`--load-info-json`, plan A1). `None` – no
    /// dump was saved (no target path given, or the write failed): the
    /// download falls back to the regular extraction.
    Video(VideoInfo, Option<PathBuf>),
    Playlist(PlaylistInfo),
}

/// A detected playlist: its title (may be missing) and the viewable
/// entries (unavailable ones are skipped by the parser).
pub struct PlaylistInfo {
    pub title: Option<String>,
    pub entries: Vec<PlaylistEntry>,
}

/// Fetch the info for `url`. When the result is a single video and
/// `save_json_to` is given, the raw `--dump-json` output is also written
/// to that path – the download phase feeds it back to yt-dlp via
/// `--load-info-json` instead of re-extracting the video from the site
/// (plan A1, measured 33.1 s -> 1.8 s for the download phase on
/// 2026-12-31). The returned [`FetchOutcome::Video`] carries the saved
/// path (`None` when the write failed).
pub fn fetch(
    yt_dlp: &Path,
    url: &str,
    cookies: Option<&Path>,
    save_json_to: Option<&Path>,
    pid_slot: &AtomicU32,
    cancel: &AtomicBool,
) -> Result<FetchOutcome> {
    let buffer = Arc::new(Mutex::new(String::new()));
    let buf = buffer.clone();
    // Keep a bounded tail of stderr lines: when yt-dlp fails, its stderr
    // carries the actual reason (bot check, unavailable video, network
    // error…) and without it the user only sees "exit code: 1".
    const ERR_TAIL_CAP: usize = 50;
    let err_tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
    let err_buf = err_tail.clone();
    // Lock discipline (plan 2.2): a guard must only ever cover the push
    // of a SINGLE line – no parsing, no allocations, nothing else while
    // it is held. The whole dump is parsed long after the child has
    // exited and both reader threads have been joined.
    let sink: process::LineSink = Arc::new(move |is_out, line| {
        if is_out {
            let mut g = buf.lock();
            g.push_str(line);
            g.push('\n');
        } else {
            // Allocate OUTSIDE the lock – the guard covers only the push.
            let owned = line.to_string();
            let mut g = err_buf.lock();
            if g.len() >= ERR_TAIL_CAP {
                g.pop_front();
            }
            g.push_back(owned);
        }
    });

    let (rt_key, rt_val) = crate::download::js_runtime();
    let mut cmd = std::process::Command::new(yt_dlp);
    cmd.arg(url)
        .arg(rt_key)
        .arg(rt_val)
        .args(["--remote-components", "ejs:github"])
        // Keep yt-dlp's cache in the `bin\` data folder, not in the user
        // profile (writing to ~/.cache may be denied on restricted machines).
        .arg("--cache-dir")
        .arg(crate::download::yt_dlp_cache_dir())
        .arg("--dump-json")
        // List a playlist WITHOUT extracting its entries (fast: one request
        // per playlist page). `--no-playlist` stays and is what keeps the
        // "single video that is also part of a playlist" case a video:
        // verified 2026-12-27 with the bundled yt-dlp 2026.12.12 –
        // a watch URL with a `list=` param yields one video, a pure
        // playlist URL still yields the playlist.
        .arg("--flat-playlist")
        .arg("--no-playlist")
        .args(["--socket-timeout", "30"]);
    if let Some(c) = cookies {
        cmd.arg("--cookies").arg(c);
    }
    // PyInstaller onefile: redirect TEMP/TMP to the app folder (see
    // process::local_temp – the bootloader may fail on the system %TEMP%).
    crate::process::local_temp(&mut cmd);

    let status = process::run_streamed(cmd, pid_slot, cancel, None, Some(sink))?;
    if !status.success() {
        // Last non-empty stderr lines – the reason yt-dlp actually failed.
        let tail = {
            let g = err_tail.lock();
            // 8 lines: Python tracebacks are verbose, 5 could be almost
            // entirely traceback and hide the actual ERROR line above it.
            crate::util::tail_lines(g.iter(), 8)
        };
        if !tail.is_empty() {
            tracing::error!("yt-dlp info stderr: {tail}");
        }
        if tail.is_empty() {
            anyhow::bail!("yt-dlp info exited with {status}");
        }
        anyhow::bail!("yt-dlp info exited with {status}: {tail}");
    }
    // The process has exited and both reader threads were joined inside
    // `run_streamed`, so nothing can push anymore. Take the buffer out
    // with an O(1) swap (no megabyte-scale clone under the lock) and
    // parse strictly AFTER the guard is dropped – no processing while
    // holding the sink lock (plan 2.2).
    let json = {
        let mut g = buffer.lock();
        std::mem::take(&mut *g)
    };
    let outcome = parse_dump(&json)?;
    // Plan A1: for a single video, save the raw dump so the download phase
    // can reuse it. A playlist is NOT saved – its dump is JSONL of flat
    // entries, not a video info object, and the playlist entries are
    // downloaded later as their own videos (each with its own analysis).
    let saved = match outcome {
        FetchOutcome::Video(_, _) => save_json_to.and_then(|p| {
            match std::fs::write(p, json.as_bytes()) {
                Ok(()) => Some(p.to_path_buf()),
                Err(e) => {
                    // `fs::write` is not atomic – remove a possibly partial
                    // file so the download phase cannot trip on a truncated
                    // JSON (the download would fail; a missing dump just
                    // falls back to the regular extraction).
                    let _ = std::fs::remove_file(p);
                    tracing::warn!("не удалось сохранить info-файл {}: {e}", p.display());
                    None
                }
            }
        }),
        FetchOutcome::Playlist(_) => None,
    };
    match outcome {
        FetchOutcome::Video(info, _) => Ok(FetchOutcome::Video(info, saved)),
        other => Ok(other),
    }
}

/// Split yt-dlp's `--dump-json` output into a single video or a playlist.
///
/// Verified against the bundled yt-dlp 2026.12.12 on 2026-12-27 (456-line
/// channel dump): a playlist arrives as JSONL – ONE flat entry per line
/// (`_type: "url"`, with `id`/`title`/`duration`/`url` plus the
/// `playlist_title` of the parent playlist); a single video arrives as one
/// JSON object. The nested `_type: "playlist"` + `entries` shape (and
/// pretty-printed multi-line JSON) is accepted too, should a yt-dlp
/// version ever dump it that way. The whole buffer is parsed as a single
/// value first; only when that fails the output is read line by line.
fn parse_dump(json: &str) -> Result<FetchOutcome> {
    let trimmed = json.trim();
    let mut acc = ParseAccumulator::new();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        acc.absorb(v);
        return acc.finish();
    }
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: serde_json::Value =
            serde_json::from_str(line).context("parse yt-dlp JSON output")?;
        acc.absorb(v);
    }
    acc.finish()
}

/// Collects the JSON objects of a yt-dlp dump while they are absorbed,
/// then classifies them into a video or a playlist.
struct ParseAccumulator {
    playlist_title: Option<String>,
    entries_raw: Vec<serde_json::Value>,
    single: Option<serde_json::Value>,
    saw_playlist: bool,
}

impl ParseAccumulator {
    fn new() -> Self {
        Self {
            playlist_title: None,
            entries_raw: Vec::new(),
            single: None,
            saw_playlist: false,
        }
    }

    fn absorb(&mut self, v: serde_json::Value) {
        let rtype = v.get("_type").and_then(|t| t.as_str()).unwrap_or("");
        if rtype == "playlist" || v.get("entries").is_some() {
            self.saw_playlist = true;
            if self.playlist_title.is_none() {
                self.playlist_title = v.get("title").and_then(|t| t.as_str()).map(str::to_string);
            }
            if let Some(arr) = v.get("entries").and_then(|e| e.as_array()) {
                self.entries_raw.extend(arr.iter().cloned());
            }
        } else if rtype == "url" {
            // Bare flat entry – the real JSONL playlist dump format. The
            // playlist title is NOT in a wrapper object here: it rides on
            // every entry (`playlist_title`, falling back to `playlist`),
            // so take it from the first entry that carries one.
            self.saw_playlist = true;
            if self.playlist_title.is_none() {
                self.playlist_title = v
                    .get("playlist_title")
                    .or_else(|| v.get("playlist"))
                    .and_then(|t| t.as_str())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string);
            }
            self.entries_raw.push(v);
        } else {
            self.single = Some(v);
        }
    }

    fn finish(self) -> Result<FetchOutcome> {
        if self.saw_playlist {
            let entries: Vec<PlaylistEntry> =
                self.entries_raw.iter().filter_map(parse_entry).collect();
            return Ok(FetchOutcome::Playlist(PlaylistInfo {
                title: self.playlist_title,
                entries,
            }));
        }
        match self.single {
            Some(v) => {
                let info: VideoInfo = serde_json::from_value(v).context("parse video info JSON")?;
                // `parse_dump` never saves a file (the write happens in
                // `fetch`, which owns the raw buffer) – `None` here.
                Ok(FetchOutcome::Video(info, None))
            }
            None => anyhow::bail!("yt-dlp info: пустой вывод"),
        }
    }
}

/// One flat playlist entry. `null` entries (private/unavailable videos in
/// the listing) are skipped; an entry without a URL is skipped too, unless
/// its id looks like a YouTube video id (11 characters) – then the watch
/// URL is constructed from it.
fn parse_entry(v: &serde_json::Value) -> Option<PlaylistEntry> {
    if v.is_null() {
        return None;
    }
    let title = v
        .get("title")
        .and_then(|t| t.as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let duration = v
        .get("duration")
        .and_then(|d| d.as_u64().or_else(|| d.as_f64().map(|f| f as u64)))
        .and_then(|d| u32::try_from(d).ok());
    let url = v
        .get("url")
        .and_then(|u| u.as_str())
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let id = v.get("id").and_then(|i| i.as_str())?;
            (id.chars().count() == 11
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .then(|| format!("https://www.youtube.com/watch?v={id}"))
        })?;
    Some(PlaylistEntry {
        title,
        duration,
        url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_video_json() {
        let json = r#"{"_type":"video","title":"Видео","id":"abc","formats":[{"format_id":"140","ext":"m4a"}]}"#;
        match parse_dump(json).unwrap() {
            FetchOutcome::Video(v, _) => {
                assert_eq!(v.title.as_deref(), Some("Видео"));
                assert_eq!(v.formats.len(), 1);
            }
            FetchOutcome::Playlist(_) => panic!("должно быть видео"),
        }
    }

    #[test]
    fn nested_playlist_json_skips_null_entries() {
        let json = r#"{"_type":"playlist","title":"Мой плейлист","entries":[
            {"_type":"url","id":"aaaaaaaaaaa","title":"Первое","duration":120,"url":"https://example.com/1"},
            null,
            {"_type":"url","id":"bbbbbbbbbbb","title":"Второе","url":"https://example.com/2"}
        ]}"#;
        match parse_dump(json).unwrap() {
            FetchOutcome::Playlist(p) => {
                assert_eq!(p.title.as_deref(), Some("Мой плейлист"));
                // The null entry (unavailable video) is skipped.
                assert_eq!(p.entries.len(), 2);
                assert_eq!(p.entries[0].title.as_deref(), Some("Первое"));
                assert_eq!(p.entries[0].duration, Some(120));
                assert_eq!(p.entries[1].url, "https://example.com/2");
            }
            FetchOutcome::Video(..) => panic!("должно быть плейлист"),
        }
    }

    #[test]
    fn entry_without_url_falls_back_to_youtube_id() {
        let json = r#"{"_type":"playlist","entries":[
            {"_type":"url","id":"dQw4w9WgXcQ","title":"Без url"}
        ]}"#;
        match parse_dump(json).unwrap() {
            FetchOutcome::Playlist(p) => {
                assert_eq!(p.entries.len(), 1);
                assert_eq!(
                    p.entries[0].url,
                    "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
                );
            }
            FetchOutcome::Video(..) => panic!(),
        }
    }

    #[test]
    fn entry_without_any_url_is_skipped() {
        // No `url` and an id that is not a YouTube video id – the entry
        // cannot be downloaded, so it is dropped instead of breaking the
        // whole playlist.
        let json = r#"{"_type":"playlist","entries":[
            {"_type":"url","id":"not-a-video-id","title":"Без url"}
        ]}"#;
        match parse_dump(json).unwrap() {
            FetchOutcome::Playlist(p) => assert!(p.entries.is_empty()),
            FetchOutcome::Video(..) => panic!(),
        }
    }

    #[test]
    fn compact_one_line_playlist() {
        // The real yt-dlp format: compact JSON on a single line.
        let json = r#"{"_type":"playlist","title":"Compact","entries":[{"_type":"url","id":"aaaaaaaaaaa","title":"One","duration":60,"url":"https://example.com/1"},{"_type":"url","id":"bbbbbbbbbbb","title":"Two","url":"https://example.com/2"}]}"#;
        match parse_dump(json).unwrap() {
            FetchOutcome::Playlist(p) => {
                assert_eq!(p.title.as_deref(), Some("Compact"));
                assert_eq!(p.entries.len(), 2);
            }
            FetchOutcome::Video(..) => panic!(),
        }
    }

    #[test]
    fn jsonl_entries_are_collected() {
        // The REAL `--dump-json` playlist format (verified 2026-12-27):
        // one flat `_type: "url"` entry per line; the playlist title rides
        // on the entries (`playlist_title`), there is no wrapper object.
        let json = "{\"_type\":\"url\",\"id\":\"a\",\"title\":\"A\",\"duration\":10,\"url\":\"https://example.com/1\",\"playlist_title\":\"Мой плейлист\"}\n{\"_type\":\"url\",\"id\":\"b\",\"title\":\"B\",\"url\":\"https://example.com/2\",\"playlist_title\":\"Мой плейлист\"}\n";
        match parse_dump(json).unwrap() {
            FetchOutcome::Playlist(p) => {
                assert_eq!(p.title.as_deref(), Some("Мой плейлист"));
                assert_eq!(p.entries.len(), 2);
                assert_eq!(p.entries[0].duration, Some(10));
            }
            FetchOutcome::Video(..) => panic!(),
        }
    }

    #[test]
    fn jsonl_entry_falls_back_to_playlist_field() {
        // Some dumps carry only `playlist` (no `playlist_title`).
        let json = "{\"_type\":\"url\",\"id\":\"a\",\"title\":\"A\",\"url\":\"https://example.com/1\",\"playlist\":\"Fallback Name\"}\n";
        match parse_dump(json).unwrap() {
            FetchOutcome::Playlist(p) => {
                assert_eq!(p.title.as_deref(), Some("Fallback Name"));
            }
            FetchOutcome::Video(..) => panic!(),
        }
    }

    #[test]
    fn empty_output_is_an_error() {
        assert!(parse_dump("").is_err());
        assert!(parse_dump("  \n  ").is_err());
    }
}
