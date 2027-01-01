use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VideoFormatInfo {
    #[serde(default)]
    pub format_id: String,
    #[serde(default)]
    pub ext: Option<String>,
    #[serde(default)]
    pub vcodec: Option<String>,
    #[serde(default)]
    pub acodec: Option<String>,
    #[serde(default)]
    pub height: Option<i32>,
    #[serde(default)]
    pub width: Option<i32>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub format_note: Option<String>,
    #[serde(default)]
    pub abr: Option<f64>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub language_preference: Option<i32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FormatSelection {
    pub video_format: Option<VideoFormatInfo>,
    pub audio_format: Option<VideoFormatInfo>,
    pub video_format_id: String,
    pub audio_format_id: Option<String>,
    pub combined: bool,
    /// Audio-only download (music, podcasts): only `audio_format`/
    /// `audio_format_id` are set, the download runs a single
    /// `yt-dlp -x --audio-format …` command (no video, no merge). The flag
    /// travels with the resumable selection, so pause/resume keeps the mode
    /// the download started in even if the setting changed meanwhile.
    /// `#[serde(default)]` keeps old history files parsable.
    #[serde(default)]
    pub audio_only: bool,
}

/// Audio-only selection (music, podcasts): the best audio stream for the
/// target container.
///
/// - "m4a": prefer a stream that is already m4a with an AAC codec – yt-dlp
///   then copies it without re-encoding (quality preserved). If there is
///   no such stream, any audio stream works (ffmpeg converts to AAC/M4A).
/// - "mp3": the conversion through ffmpeg is needed anyway, so any stream
///   works – the highest bitrate wins.
pub fn select_audio(formats: &[VideoFormatInfo], audio_format: &str) -> Result<FormatSelection> {
    let preferred = if audio_format == "m4a" {
        find_audio(formats, Some(("m4a", &["mp4a", "aac"])))
    } else {
        None
    };
    let audio = preferred
        .or_else(|| find_audio(formats, None))
        .context("no audio formats found")?;
    Ok(FormatSelection {
        video_format: None,
        audio_format: Some(audio.clone()),
        video_format_id: String::new(),
        audio_format_id: Some(audio.format_id),
        combined: false,
        audio_only: true,
    })
}

/// The best audio-only stream (no video codec, http/https transport).
/// Optional filter `container`: the stream must have the given extension
/// and one of the given codec substrings (e.g. m4a + mp4a/aac). Ordering:
/// original-language track first (the same rule as the video path), then
/// the highest average bitrate.
fn find_audio(
    formats: &[VideoFormatInfo],
    container: Option<(&str, &[&str])>,
) -> Option<VideoFormatInfo> {
    formats
        .iter()
        .filter(|f| {
            let Some(acodec) = f.acodec.as_deref().filter(|a| *a != "none") else {
                return false;
            };
            if f.vcodec.as_deref().is_some_and(|v| v != "none") {
                return false;
            }
            if !is_http(f) {
                return false;
            }
            if let Some((ext, codecs)) = container {
                if f.ext.as_deref() != Some(ext) {
                    return false;
                }
                if !codecs.iter().any(|c| acodec.contains(c)) {
                    return false;
                }
            }
            true
        })
        .max_by(|a, b| {
            // Plan item A4: the original-language head is shared with the
            // min_by call site (find_best_audio) via `original_cmp`.
            if let Some(o) = original_cmp(a, b) {
                return o;
            }
            abr(a)
                .partial_cmp(&abr(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .cloned()
}

/// The format-selection options grouped into one request (plan 2.2):
/// replaces the loose `compat`/`target`/`require_audio` parameters in
/// the selection helpers. `Default` holds the old "normal mode" values:
/// `compat: false`, `target: None` (best), `require_audio: false`.
#[derive(Clone, Debug, Default)]
struct FormatRequest {
    /// Compatibility mode: mp4/m4a with h264/aac only, height ≤ 1080.
    compat: bool,
    /// Height cap parsed from the quality setting; `None` = best.
    target: Option<i32>,
    /// The candidate must carry an audio stream (true for the combined
    /// pick, false for the separate video pick).
    require_audio: bool,
}

pub fn select(formats: &[VideoFormatInfo], quality: &str, compat: bool) -> Result<FormatSelection> {
    let target = parse_quality(quality, compat);
    // One request per pick mode (plan 2.2): the combined candidate must
    // carry an audio stream, the separate video candidate must not.
    let combined_req = FormatRequest {
        compat,
        target,
        require_audio: true,
    };
    let separate_req = FormatRequest {
        compat,
        target,
        ..Default::default()
    };
    let combined = find_best_video(formats, &combined_req);
    let video = find_best_video(formats, &separate_req);
    let audio = find_best_audio(formats, &separate_req);

    // Prefer separate video+audio when they are at least as good as the
    // combined candidate. Written as match/if-let instead of the old
    // `is_some()` checks followed by `unwrap()` (plan 2.2): the unwraps
    // are gone, the logic (and the short-circuit order) is unchanged.
    if !compat && let (Some(v), Some(a)) = (video.as_ref(), audio.as_ref()) {
        let prefer_separate = match (&combined, target) {
            (None, _) => true,
            (Some(c), Some(t)) => height(v) == t && height(c) < t,
            (Some(c), None) => height(v) > height(c),
        };
        if prefer_separate {
            return Ok(build_separate(v.clone(), a.clone()));
        }
    }
    if let Some(c) = combined {
        return Ok(build_combined(c));
    }
    if let (Some(v), Some(a)) = (video, audio) {
        return Ok(build_separate(v, a));
    }
    anyhow::bail!("no suitable formats found")
}

fn find_best_video(formats: &[VideoFormatInfo], req: &FormatRequest) -> Option<VideoFormatInfo> {
    formats
        .iter()
        .filter(|f| {
            let Some(vcodec) = f.vcodec.as_deref().filter(|v| *v != "none") else {
                return false;
            };
            let has_audio = f.acodec.as_deref().is_some_and(|a| a != "none");
            if has_audio != req.require_audio {
                return false;
            }
            if !is_http(f) {
                return false;
            }
            if req.compat {
                if f.ext.as_deref() != Some("mp4") {
                    return false;
                }
                if !vcodec.contains("avc1") && !vcodec.contains("h264") {
                    return false;
                }
                if req.require_audio
                    && !f
                        .acodec
                        .as_deref()
                        .is_some_and(|a| a.contains("mp4a") || a.contains("aac"))
                {
                    return false;
                }
                let cap = req.target.map_or(1080, |t| t.min(1080));
                return f.height.is_some_and(|h| h <= cap);
            }
            req.target.is_none_or(|t| f.height.is_some_and(|h| h <= t))
        })
        .max_by_key(|f| height(f))
        .cloned()
}

fn find_best_audio(formats: &[VideoFormatInfo], req: &FormatRequest) -> Option<VideoFormatInfo> {
    formats
        .iter()
        .filter(|f| {
            let Some(acodec) = f.acodec.as_deref().filter(|a| *a != "none") else {
                return false;
            };
            if f.vcodec.as_deref().is_some_and(|v| v != "none") {
                return false;
            }
            if !is_http(f) {
                return false;
            }
            if req.compat {
                if f.ext.as_deref() != Some("m4a") {
                    return false;
                }
                if !acodec.contains("mp4a") && !acodec.contains("aac") {
                    return false;
                }
            }
            true
        })
        .min_by(|a, b| {
            // Plan item A4: the same shared original-language head,
            // reversed for the min direction.
            if let Some(o) = original_cmp(a, b) {
                return o.reverse();
            }
            if !req.compat {
                let pa = container_priority(a.ext.as_deref());
                let pb = container_priority(b.ext.as_deref());
                if pa != pb {
                    return pb.cmp(&pa);
                }
            }
            abr(b)
                .partial_cmp(&abr(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .cloned()
}

fn is_http(f: &VideoFormatInfo) -> bool {
    matches!(f.protocol.as_deref(), Some("http") | Some("https"))
}
fn height(f: &VideoFormatInfo) -> i32 {
    f.height.unwrap_or(0)
}
fn abr(f: &VideoFormatInfo) -> f64 {
    f.abr.unwrap_or(0.0)
}

fn is_original(f: &VideoFormatInfo) -> bool {
    f.language_preference.is_some_and(|p| p >= 10)
        || f.format_note
            .as_deref()
            .is_some_and(|n| n.to_lowercase().contains("original"))
}

/// The original-language head shared by the selection comparators (plan
/// item A4): an original-language track always beats a dubbed/secondary
/// one. `Some(Greater)` when `a` is the original, `Some(Less)` when `b`
/// is; `None` when both are original or both derived – the caller then
/// continues with its own key. The `min_by` call site reverses the result.
fn original_cmp(a: &VideoFormatInfo, b: &VideoFormatInfo) -> Option<std::cmp::Ordering> {
    match (is_original(a), is_original(b)) {
        (true, false) => Some(std::cmp::Ordering::Greater),
        (false, true) => Some(std::cmp::Ordering::Less),
        _ => None,
    }
}

fn container_priority(ext: Option<&str>) -> u8 {
    match ext.map(str::to_ascii_lowercase).as_deref() {
        Some("m4a") => 3,
        Some("mp4") => 2,
        Some("webm") => 1,
        _ => 0,
    }
}

fn build_combined(f: VideoFormatInfo) -> FormatSelection {
    FormatSelection {
        video_format_id: f.format_id.clone(),
        video_format: Some(f),
        audio_format: None,
        audio_format_id: None,
        combined: true,
        audio_only: false,
    }
}
fn build_separate(v: VideoFormatInfo, a: VideoFormatInfo) -> FormatSelection {
    FormatSelection {
        video_format_id: v.format_id.clone(),
        audio_format_id: Some(a.format_id.clone()),
        video_format: Some(v),
        audio_format: Some(a),
        combined: false,
        audio_only: false,
    }
}

fn parse_quality(q: &str, compat: bool) -> Option<i32> {
    let q = q.trim().to_lowercase();
    if q.is_empty() {
        return compat.then_some(1080);
    }
    if let Ok(n) = q.parse::<i32>() {
        return Some(if compat { n.min(1080) } else { n });
    }
    let n = match q.as_str() {
        "best" | "max" => return None,
        "2160p" | "2160" | "4k" => 2160,
        "1440p" | "1440" | "2k" => 1440,
        "1080p" | "1080" => 1080,
        "720p" | "720" => 720,
        "480p" | "480" => 480,
        "360p" | "360" => 360,
        "240p" | "240" => 240,
        "144p" | "144" | "worst" => 144,
        _ => return compat.then_some(1080),
    };
    Some(if compat { n.min(1080) } else { n })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An audio-only stream (no video), as YouTube lists them: 140 =
    /// m4a/AAC, 251/250/249 = webm/opus at various bitrates.
    fn audio(format_id: &str, ext: &str, acodec: &str, abr: f64) -> VideoFormatInfo {
        VideoFormatInfo {
            format_id: format_id.into(),
            ext: Some(ext.into()),
            vcodec: Some("none".into()),
            acodec: Some(acodec.into()),
            abr: Some(abr),
            protocol: Some("https".into()),
            ..Default::default()
        }
    }

    /// A combined video+audio stream – must never be picked as "audio".
    fn with_video(format_id: &str) -> VideoFormatInfo {
        VideoFormatInfo {
            format_id: format_id.into(),
            ext: Some("mp4".into()),
            vcodec: Some("vp9".into()),
            acodec: Some("vorbis".into()),
            height: Some(720),
            abr: Some(128.0),
            protocol: Some("https".into()),
            ..Default::default()
        }
    }

    #[test]
    fn m4a_target_prefers_m4a_aac_stream() {
        // 251 (webm/opus, higher bitrate) vs 140 (m4a/aac): for the m4a
        // target the already-m4a stream wins – yt-dlp copies it without
        // re-encoding, so the quality is preserved.
        let formats = vec![
            audio("251", "webm", "opus", 160.0),
            audio("140", "m4a", "mp4a.40.2", 128.0),
        ];
        let sel = select_audio(&formats, "m4a").expect("выбор должен быть");
        assert!(sel.audio_only);
        assert!(!sel.combined);
        assert!(sel.video_format.is_none());
        assert_eq!(sel.audio_format_id.as_deref(), Some("140"));
    }

    #[test]
    fn m4a_target_falls_back_to_any_audio() {
        // No m4a stream at all: the highest-bitrate opus stream is
        // picked, yt-dlp converts it to AAC/M4A with ffmpeg.
        let formats = vec![
            audio("250", "webm", "opus", 100.0),
            audio("251", "webm", "opus", 160.0),
        ];
        let sel = select_audio(&formats, "m4a").expect("выбор должен быть");
        assert_eq!(sel.audio_format_id.as_deref(), Some("251"));
    }

    #[test]
    fn mp3_target_picks_highest_bitrate() {
        // The conversion is needed anyway – the highest bitrate wins
        // regardless of the container.
        let formats = vec![
            audio("140", "m4a", "mp4a.40.2", 128.0),
            audio("251", "webm", "opus", 160.0),
        ];
        let sel = select_audio(&formats, "mp3").expect("выбор должен быть");
        assert_eq!(sel.audio_format_id.as_deref(), Some("251"));
    }

    #[test]
    fn video_streams_are_ignored() {
        // A combined video+audio stream must never be picked as "audio".
        let formats = vec![with_video("18"), audio("140", "m4a", "mp4a.40.2", 128.0)];
        let sel = select_audio(&formats, "m4a").expect("выбор должен быть");
        assert_eq!(sel.audio_format_id.as_deref(), Some("140"));
    }

    #[test]
    fn non_http_streams_rejected() {
        // Only http/https streams are downloadable by a single command.
        let formats = vec![VideoFormatInfo {
            format_id: "hls-audio".into(),
            ext: Some("m4a".into()),
            vcodec: Some("none".into()),
            acodec: Some("mp4a.40.2".into()),
            protocol: Some("m3u8_native".into()),
            ..Default::default()
        }];
        assert!(select_audio(&formats, "m4a").is_err());
    }

    #[test]
    fn no_audio_at_all_is_error() {
        let formats = vec![with_video("18")];
        assert!(select_audio(&formats, "mp3").is_err());
    }

    #[test]
    fn video_selection_is_not_audio_only() {
        // The video path keeps `audio_only: false` (old behavior).
        let formats = vec![with_video("18")];
        let sel = select(&formats, "720", false).expect("выбор должен быть");
        assert!(!sel.audio_only);
    }

    // --- Plan item A4: the shared original-language comparator head. ---

    #[test]
    fn original_cmp_orders_original_first() {
        // An original-language track (language_preference >= 10 OR
        // "original" in the note) beats a dubbed one; any other pair is
        // a tie (None) and the caller continues with its own key.
        let mut orig_pref = audio("140", "m4a", "mp4a.40.2", 128.0);
        orig_pref.language_preference = Some(10);
        let mut orig_note = audio("251", "webm", "opus", 160.0);
        orig_note.format_note = Some("Original".into());
        let dub = audio("249", "webm", "opus", 50.0);
        assert_eq!(
            original_cmp(&orig_pref, &dub),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            original_cmp(&dub, &orig_note),
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(original_cmp(&orig_pref, &orig_note), None);
        assert_eq!(
            original_cmp(&dub, &audio("250", "webm", "opus", 100.0)),
            None
        );
    }

    #[test]
    fn find_audio_prefers_original_over_bitrate() {
        // The original-language track wins even when the dubbed one has
        // the higher bitrate (the max_by head, plan item A4).
        let mut orig = audio("140", "m4a", "mp4a.40.2", 128.0);
        orig.language_preference = Some(12);
        let dub = audio("251", "webm", "opus", 160.0);
        let formats = vec![dub, orig];
        let sel = select_audio(&formats, "mp3").expect("выбор должен быть");
        assert_eq!(sel.audio_format_id.as_deref(), Some("140"));
    }

    // --- Plan item F10: parse_quality and the video-path select(). ---

    /// A video-only stream (no audio) at the given height.
    fn video_only(format_id: &str, height: i32) -> VideoFormatInfo {
        VideoFormatInfo {
            format_id: format_id.into(),
            ext: Some("mp4".into()),
            vcodec: Some("vp9".into()),
            acodec: Some("none".into()),
            height: Some(height),
            protocol: Some("https".into()),
            ..Default::default()
        }
    }

    /// A combined video+audio stream at the given height.
    fn combined_stream(format_id: &str, height: i32) -> VideoFormatInfo {
        VideoFormatInfo {
            format_id: format_id.into(),
            ext: Some("mp4".into()),
            vcodec: Some("vp9".into()),
            acodec: Some("vorbis".into()),
            height: Some(height),
            abr: Some(128.0),
            protocol: Some("https".into()),
            ..Default::default()
        }
    }

    #[test]
    fn parse_quality_mappings() {
        // Empty: best in normal mode, the 1080 compat default in compat.
        assert_eq!(parse_quality("", false), None);
        assert_eq!(parse_quality("", true), Some(1080));
        // Keywords (case-insensitive, trimmed).
        assert_eq!(parse_quality("best", false), None);
        assert_eq!(parse_quality("MAX", false), None);
        assert_eq!(parse_quality("worst", false), Some(144));
        assert_eq!(parse_quality("4K", false), Some(2160));
        assert_eq!(parse_quality(" 720p ", false), Some(720));
        assert_eq!(parse_quality("360", false), Some(360));
        // Numeric caps: compat clamps to 1080, plain mode does not.
        assert_eq!(parse_quality("2160", true), Some(1080));
        assert_eq!(parse_quality("3000", false), Some(3000));
        // Garbage: None in plain mode, the compat default in compat.
        assert_eq!(parse_quality("abc", false), None);
        assert_eq!(parse_quality("abc", true), Some(1080));
    }

    #[test]
    fn select_prefers_separate_when_video_beats_combined() {
        // The combined stream caps at 480 while a separate 720 video +
        // 140 audio pair exists and no target is set -> separate wins
        // (height(v) > height(c)).
        let formats = vec![
            combined_stream("c480", 480),
            video_only("v720", 720),
            audio("140", "m4a", "mp4a.40.2", 128.0),
        ];
        let sel = select(&formats, "best", false).expect("выбор должен быть");
        assert!(!sel.combined);
        assert!(!sel.audio_only);
        assert_eq!(sel.video_format_id, "v720");
        assert_eq!(sel.audio_format_id.as_deref(), Some("140"));
    }

    #[test]
    fn select_takes_combined_when_it_is_best() {
        // The combined stream is the tallest one – there is no separate
        // pair to prefer, the single command wins.
        let formats = vec![
            combined_stream("c1080", 1080),
            video_only("v720", 720),
            audio("140", "m4a", "mp4a.40.2", 128.0),
        ];
        let sel = select(&formats, "best", false).expect("выбор должен быть");
        assert!(sel.combined);
        assert_eq!(sel.video_format_id, "c1080");
        assert!(sel.audio_format_id.is_none());
    }

    #[test]
    fn select_target_height_filters_candidates() {
        // 720 target: the 1080 streams are out. Combined and separate
        // are both 720 – height(v)==t and height(c)==t, so separate is
        // NOT preferred and the single command keeps the pick.
        let formats = vec![
            combined_stream("c1080", 1080),
            combined_stream("c720", 720),
            video_only("v720", 720),
            audio("140", "m4a", "mp4a.40.2", 128.0),
        ];
        let sel = select(&formats, "720", false).expect("выбор должен быть");
        assert!(sel.combined);
        assert_eq!(sel.video_format_id, "c720");
    }

    #[test]
    fn select_compat_mode_limits_to_mp4_h264() {
        // Compat: the vp9 combined stream is out; the avc1/aac 720
        // combined stream wins. Without an explicit target the compat
        // cap is 1080 (parse_quality("", true)).
        let formats = vec![
            combined_stream("vp9-1080", 1080),
            VideoFormatInfo {
                format_id: "avc720".into(),
                ext: Some("mp4".into()),
                vcodec: Some("avc1.640020".into()),
                acodec: Some("mp4a.40.2".into()),
                height: Some(720),
                abr: Some(128.0),
                protocol: Some("https".into()),
                ..Default::default()
            },
            audio("140", "m4a", "mp4a.40.2", 128.0),
        ];
        let sel = select(&formats, "", true).expect("выбор должен быть");
        assert!(sel.combined);
        assert_eq!(sel.video_format_id, "avc720");
    }

    #[test]
    fn select_without_suitable_formats_is_error() {
        // Video-only without any audio stream: no combined candidate,
        // separate needs audio -> error. Empty list -> error too.
        let formats = vec![video_only("v720", 720)];
        assert!(select(&formats, "best", false).is_err());
        assert!(select(&[], "best", false).is_err());
    }
}
