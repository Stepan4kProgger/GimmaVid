const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Case-insensitive check against the reserved DOS device names. The old
/// `RESERVED.contains(&s.to_uppercase())` allocated a String on every
/// call; all names are pure ASCII, so `eq_ignore_ascii_case` over the
/// list is allocation-free and behaves identically for them.
fn is_reserved(s: &str) -> bool {
    RESERVED.iter().any(|name| s.eq_ignore_ascii_case(name))
}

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
    if is_reserved(&s) {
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

/// Safety-net cap for the `exists()` retry loops in `unique_path`/
/// `unique_dir`. The check-then-use race (TOCTOU: someone creates the
/// file right after our `exists()` probe) is acceptable in practice –
/// the window is tiny and a duplicate name only affects a local
/// download target – but the loops were UNBOUNDED, so a pathological
/// directory (e.g. thousands of colliding names) could spin forever.
/// After this many numbered candidates the last one is returned as-is.
const MAX_UNIQUE_ATTEMPTS: usize = 1000;

/// Unique name: if the file already exists, a timestamp is appended.
pub fn unique_path(dir: &std::path::Path, base: &str, ext: &str) -> std::path::PathBuf {
    let mut p = dir.join(format!("{base}{ext}"));
    if !p.exists() {
        return p;
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    p = dir.join(format!("{base}_{stamp}{ext}"));
    let mut i = 1;
    let mut tries = 0;
    // Bounded by MAX_UNIQUE_ATTEMPTS (TOCTOU is acceptable here – see
    // the constant); on exceeding the cap the last candidate is returned.
    while p.exists() && tries < MAX_UNIQUE_ATTEMPTS {
        p = dir.join(format!("{base}_{stamp}_{i}{ext}"));
        i += 1;
        tries += 1;
    }
    p
}

/// Playlist subfolder path: if a folder (or file) with this name already
/// exists in `dir`, a numeric suffix is added – " (2)", " (3)"… (user
/// decision 2026-12-27: no dialogs – the target user should not have to
/// decide anything). `base` is expected to be already sanitized; the
/// suffix keeps the same sanitized shape so the whole name stays within
/// the filesystem limits.
pub fn unique_dir(dir: &std::path::Path, base: &str) -> std::path::PathBuf {
    let mut p = dir.join(base);
    if !p.exists() {
        return p;
    }
    let mut i = 2;
    let mut tries = 0;
    // Bounded by MAX_UNIQUE_ATTEMPTS (TOCTOU is acceptable here – see
    // the constant); on exceeding the cap the last candidate is returned.
    loop {
        p = dir.join(format!("{base} ({i})"));
        tries += 1;
        if !p.exists() || tries >= MAX_UNIQUE_ATTEMPTS {
            return p;
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_reserved_matches_case_insensitively_without_allocation() {
        // Exact reserved device names, in any ASCII case, are reserved.
        assert!(is_reserved("CON"));
        assert!(is_reserved("con"));
        assert!(is_reserved("Com1"));
        assert!(is_reserved("LPT9"));
        assert!(is_reserved("nul"));
        // Near-misses and ordinary names are NOT reserved: the old
        // to_uppercase()+contains path and this ASCII compare must agree.
        assert!(!is_reserved("console")); // longer than CON
        assert!(!is_reserved("CONSOLE"));
        assert!(!is_reserved("video"));
        assert!(!is_reserved(""));
        assert!(!is_reserved("com10")); // not in the list (only COM1..COM9)
    }

    #[test]
    fn sanitize_prefixes_reserved_names() {
        // A reserved device name gets an underscore prefix so it is a
        // legal filename (the behaviour is unchanged by the refactor).
        assert_eq!(sanitize("CON", 100), "_CON");
        assert_eq!(sanitize("con", 100), "_con");
        assert_eq!(sanitize("Плейлист", 100), "Плейлист");
    }

    #[test]
    fn unique_dir_suffixes_existing_folders() {
        // Isolated temp dir (process id + nanos – no collisions between runs).
        let dir = std::env::temp_dir().join(format!(
            "gimma-unique-dir-test-{}-{}",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir(dir.join("Плейлист")).unwrap();

        // A free name is returned as-is.
        let p1 = unique_dir(&dir, "Свободное");
        assert_eq!(p1.file_name().unwrap(), "Свободное");

        // An existing name gets " (2)", then " (3)".
        let p2 = unique_dir(&dir, "Плейлист");
        assert_eq!(p2.file_name().unwrap(), "Плейлист (2)");
        std::fs::create_dir(&p2).unwrap();
        let p3 = unique_dir(&dir, "Плейлист");
        assert_eq!(p3.file_name().unwrap(), "Плейлист (3)");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_path_separates_same_name_files() {
        // Plan item A6 (regression): the final download name goes through
        // unique_path on EVERY branch (final_filename, state.rs) – two
        // files with the same name in one directory must get different
        // paths (timestamp suffix, then a numbered candidate).
        let dir = std::env::temp_dir().join(format!(
            "gimma-unique-path-test-{}-{}",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p1 = unique_path(&dir, "Трек", ".mp3");
        assert_eq!(p1.file_name().unwrap(), "Трек.mp3");
        std::fs::write(&p1, b"x").unwrap();

        // Same name again: a timestamped path, different from p1.
        let p2 = unique_path(&dir, "Трек", ".mp3");
        assert_ne!(p1, p2);
        std::fs::write(&p2, b"y").unwrap();

        // And once more inside the same second: the numbered candidate.
        let p3 = unique_path(&dir, "Трек", ".mp3");
        assert_ne!(p1, p3);
        assert_ne!(p2, p3);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
