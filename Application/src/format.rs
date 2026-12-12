use anyhow::Result;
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
}

pub fn select(formats: &[VideoFormatInfo], quality: &str, compat: bool) -> Result<FormatSelection> {
    let target = parse_quality(quality, compat);
    let combined = find_best_video(formats, compat, target, true);
    let video = find_best_video(formats, compat, target, false);
    let audio = find_best_audio(formats, compat);

    let prefer_separate = !compat
        && video.is_some()
        && audio.is_some()
        && match (&combined, target) {
            (None, _) => true,
            (Some(c), Some(t)) => height(video.as_ref().unwrap()) == t && height(c) < t,
            (Some(c), None) => height(video.as_ref().unwrap()) > height(c),
        };

    if prefer_separate {
        return Ok(build_separate(video.unwrap(), audio.unwrap()));
    }
    if let Some(c) = combined {
        return Ok(build_combined(c));
    }
    if let (Some(v), Some(a)) = (video, audio) {
        return Ok(build_separate(v, a));
    }
    anyhow::bail!("no suitable formats found")
}

fn find_best_video(
    formats: &[VideoFormatInfo],
    compat: bool,
    target: Option<i32>,
    require_audio: bool,
) -> Option<VideoFormatInfo> {
    formats
        .iter()
        .filter(|f| {
            let Some(vcodec) = f.vcodec.as_deref().filter(|v| *v != "none") else {
                return false;
            };
            let has_audio = f.acodec.as_deref().is_some_and(|a| a != "none");
            if has_audio != require_audio {
                return false;
            }
            if !is_http(f) {
                return false;
            }
            if compat {
                if f.ext.as_deref() != Some("mp4") {
                    return false;
                }
                if !vcodec.contains("avc1") && !vcodec.contains("h264") {
                    return false;
                }
                if require_audio
                    && !f
                        .acodec
                        .as_deref()
                        .is_some_and(|a| a.contains("mp4a") || a.contains("aac"))
                {
                    return false;
                }
                let cap = target.map_or(1080, |t| t.min(1080));
                return f.height.is_some_and(|h| h <= cap);
            }
            target.is_none_or(|t| f.height.is_some_and(|h| h <= t))
        })
        .max_by_key(|f| height(f))
        .cloned()
}

fn find_best_audio(formats: &[VideoFormatInfo], compat: bool) -> Option<VideoFormatInfo> {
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
            if compat {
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
            let oa = is_original(a);
            let ob = is_original(b);
            if oa != ob {
                return if oa {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
            }
            if !compat {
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
    }
}
fn build_separate(v: VideoFormatInfo, a: VideoFormatInfo) -> FormatSelection {
    FormatSelection {
        video_format_id: v.format_id.clone(),
        audio_format_id: Some(a.format_id.clone()),
        video_format: Some(v),
        audio_format: Some(a),
        combined: false,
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
