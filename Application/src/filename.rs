const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

pub fn sanitize(raw: &str, max_len: usize) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    trim_trailing(&mut s);
    if RESERVED.contains(&s.to_uppercase().as_str()) {
        s = format!("_{s}");
    }
    if s.chars().count() > max_len {
        s = s.chars().take(max_len).collect();
        trim_trailing(&mut s);
    }
    if s.is_empty() {
        s = format!("video_{}", chrono::Local::now().timestamp());
    }
    s
}

fn trim_trailing(s: &mut String) {
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
}

pub fn extension_for(ext: Option<&str>, is_video: bool) -> String {
    if let Some(e) = ext.filter(|e| !e.trim().is_empty()) {
        return format!(".{e}");
    }
    if is_video {
        ".mp4".into()
    } else {
        ".m4a".into()
    }
}

/// Unique name: if the file already exists, a timestamp is appended.
pub fn unique_path(dir: &std::path::Path, base: &str, ext: &str) -> std::path::PathBuf {
    let mut p = dir.join(format!("{base}{ext}"));
    if !p.exists() {
        return p;
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    p = dir.join(format!("{base}_{stamp}{ext}"));
    let mut i = 1;
    while p.exists() {
        p = dir.join(format!("{base}_{stamp}_{i}{ext}"));
        i += 1;
    }
    p
}
