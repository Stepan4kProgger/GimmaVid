//! Loopback HTTP server that serves the ONE video file the viewer has open.
//!
//! Why not `file://` directly (verified on the user's machine):
//! Chromium blocks cross-origin MEDIA loads – a `file://` page has the
//! `null` origin, and WebView2 refuses to play a media file from another
//! folder without `--allow-file-access-from-files`. The symptom was exact:
//! the audio played, the picture failed with "failed to load". Hence this
//! server: the file is served over loopback HTTP with Range support, so the
//! page and the media share one origin and no CORS exemption is needed.
//!
//! Security surface (extend ONLY as a last-resort fallback):
//! - listens on 127.0.0.1 only, on an ephemeral port: nothing OUTSIDE the
//!   machine can reach it. A LOCAL process, however, can enumerate the
//!   listening sockets and read the open file – the ephemeral port is not
//!   a secret from local code (plan item D13). Accepted as-is: any such
//!   process could read the same file from disk directly, so a token in
//!   the URL would add no real protection, and the documented policy
//!   extends this surface only as a last-resort fallback;
//! - serves exactly ONE file at a time – the one the viewer has open,
//!   switched via [`set_file`] and cleared when the viewer window closes;
//!   with no file set every request gets 404;
//! - no directory listing, no path handling beyond the two fixed paths:
//!   `/` is a tiny HTML page that embeds the file in a native player
//!   element, `/file` is the media bytes; anything else is 404;
//! - no CORS headers: a foreign website may trigger a request but cannot
//!   read the bytes cross-origin.
//!
//! Why `/` is an HTML page and not the media itself: navigating the viewer
//! straight to `/file` made Chromium treat the raw media as the main-frame
//! document. Its media-document flow cancels the document load mid-transfer
//! (the browser resets the connection), and WebView2 then reported
//! `CONNECTION_ABORTED (9)` – diagnosed 2026-12-27 from the request log and
//! window screenshots. A tiny page keeps the document load trivially
//! successful and lets the `<video>`/`<audio>` element do the ranged fetches
//! on `/file` instead. Autoplay needs no extra wiring: wry's default
//! attributes already pass `--autoplay-policy=no-user-gesture-required`
//! (the click that opened the viewer lives in the native egui window, so the
//! page has no user activation of its own).
//!
//! The server runs for the whole process lifetime (like the extension
//! server, but without a stop switch – the viewer has no toggle); threads
//! die with the process.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use parking_lot::Mutex;

use crate::http_serve;

/// The file currently served; `None` = every request gets 404.
static CURRENT: Mutex<Option<PathBuf>> = Mutex::new(None);
/// The bound port, published once the listener is up.
static PORT: Mutex<Option<u16>> = Mutex::new(None);
/// Guard against spawning the accept loop twice (set before the spawn).
static SPAWNED: AtomicBool = AtomicBool::new(false);

const READ_TIMEOUT: Duration = Duration::from_secs(10);
const CHUNK: usize = 64 * 1024;

/// Returns the server port, starting the server on first call. Binding is
/// synchronous and local (microseconds), so calling it from the UI thread
/// is fine. `None` = the bind failed (the viewer then reports an error).
pub fn ensure_running() -> Option<u16> {
    if let Some(port) = *PORT.lock() {
        return Some(port);
    }
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let port = listener.local_addr().ok()?.port();
    if !SPAWNED.swap(true, Ordering::SeqCst) {
        let spawned = std::thread::Builder::new()
            .name("video-server".into())
            .spawn(move || {
                // Blocking accept via the shared loop (http_serve): the old
                // 150 ms non-blocking poll only added latency. This server
                // has no stop switch (it lives with the process), so no
                // wake watchdog is passed.
                http_serve::serve_connections(&listener, None, "видео-сервер", |s| {
                    // Thread-per-connection is intentional (one viewer);
                    // do not change it.
                    std::thread::spawn(move || handle_conn(s));
                });
            });
        if spawned.is_err() {
            // Plan item B8: publish nothing when the accept thread failed
            // to spawn – a port without a listener behind it would make
            // every viewer connect refuse forever. Reset the guard so a
            // later call can retry the spawn.
            SPAWNED.store(false, Ordering::SeqCst);
            tracing::warn!("видео-сервер: поток приёмщика не запущен");
            return None;
        }
    }
    // Plan item B8: the port is published ONLY after the accept loop is
    // confirmed spawned; a failed spawn returns None (above) without
    // leaving a half-set state behind.
    *PORT.lock() = Some(port);
    tracing::info!("видео-сервер слушает 127.0.0.1:{port}");
    Some(port)
}

/// Switch the served file. `None` (viewer window closed) makes every
/// request 404 – the loopback surface disappears with the window.
pub fn set_file(path: Option<&Path>) {
    *CURRENT.lock() = path.map(|p| p.to_path_buf());
    match path {
        Some(p) => tracing::info!("видео-сервер: роздаётся файл {}", p.display()),
        None => tracing::info!("видео-сервер: файл раздачи закрыт"),
    }
}

/// One connection: request head only (GET/HEAD, no body), then the file.
///
/// Every step is logged (2026-12-27 diagnostics): the viewer reported
/// `CONNECTION_ABORTED` from WebView2 with nothing on our side, so the log
/// must show whether the browser's requests arrive at all, what we answer,
/// and where a stream dies.
fn handle_conn(mut stream: TcpStream) {
    // Blocking mode is mandatory here. Historical root cause (diagnosed
    // 2026-12-27): the listener used to be non-blocking and on Windows the
    // accepted socket came out non-blocking too – a write that met a full
    // send buffer failed with WSAEWOULDBLOCK (10035) instead of waiting,
    // truncating the 33 MB transfer (WebView2 reported CONNECTION_ABORTED
    // (9)). The listener is blocking now, so accepted sockets are blocking
    // by default; the explicit call stays as a cheap safeguard for the
    // stalled-reader regression test. Force blocking so `write_all` waits.
    stream.set_nonblocking(false).ok();
    stream.set_read_timeout(Some(READ_TIMEOUT)).ok();
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "неизвестно".to_string());
    // Head reader as before: 2 KiB initial buffer, 1 KiB read chunks, 8 KiB
    // cap. The video server has no request bodies (GET/HEAD only).
    let opts = http_serve::HeadOptions {
        initial_capacity: 2048,
        tmp_chunk: 1024,
        max_head_bytes: 8192,
    };
    let head_buf = match http_serve::read_head(&mut stream, opts) {
        http_serve::HeadOutcome::Complete { head, .. } => head,
        // Over the cap: parse whatever arrived, exactly like the old
        // read_head did (it returned the whole buffer on the cap too).
        http_serve::HeadOutcome::Oversized(buf) => buf,
        http_serve::HeadOutcome::Eof => {
            tracing::info!("видео-сервер: {peer}: соединение закрыто без запроса");
            return;
        }
        http_serve::HeadOutcome::Failed(e) => {
            tracing::warn!("видео-сервер: {peer}: чтение запроса не удалось: {e}");
            return;
        }
    };
    let head = String::from_utf8_lossy(&head_buf);
    // Lenient parse (the old inline one): a head without a proper request
    // line keeps empty method/path and falls through to the 405 below.
    let parsed =
        http_serve::parse_request_head(&head).unwrap_or_else(http_serve::RequestHead::empty);
    let method = parsed.method;
    let path = parsed.path;
    let range_header = parsed.headers.get("range").cloned();
    tracing::info!(
        "видео-сервер: запрос от {peer}: {method} {path}{}",
        range_header
            .as_deref()
            .map(|r| format!(", Range: {r}"))
            .unwrap_or_default()
    );

    if method != "GET" && method != "HEAD" {
        tracing::warn!("видео-сервер: {peer}: метод {method} не поддерживается");
        http_serve::respond_simple(&mut stream, "405 Method Not Allowed", b"method not allowed");
        return;
    }
    // Only the two canonical paths; anything else is 404 – the server has
    // no routing surface beyond the single open file.
    let p = path.split('?').next().unwrap_or("");
    if p != "/" && p != "/file" {
        // Normal browser noise (e.g. an automatic /favicon.ico probe), not
        // an error – debug so the working log stays clean.
        tracing::debug!("видео-сервер: {peer}: путь {p} не обслуживается");
        http_serve::respond_simple(&mut stream, "404 Not Found", b"not found");
        return;
    }
    let Some(file) = CURRENT.lock().clone() else {
        tracing::info!("видео-сервер: {peer}: файл не открыт");
        http_serve::respond_simple(&mut stream, "404 Not Found", b"no file is open");
        return;
    };
    // Plan item D9: ONE content_type lookup per request – the /file path
    // used to recompute it 2-3 times.
    let fctype = content_type(&file);
    // `/` = the player page (the WebView's main-frame document), `/file` =
    // the media bytes. See the module doc for why the document must not be
    // the media itself.
    if p == "/" {
        // The page is static HTML, but a vanished file still deserves the
        // plain 404 (same wording as before the B9 rework).
        if std::fs::metadata(&file).is_err() {
            tracing::warn!("видео-сервер: {peer}: файл недоступен: {}", file.display());
            http_serve::respond_simple(&mut stream, "404 Not Found", b"file is not available");
            return;
        }
        let tag = if fctype.starts_with("audio/") {
            "audio"
        } else {
            "video"
        };
        let page = player_page(tag);
        tracing::info!("видео-сервер: {peer}: отдаю страницу просмотра");
        let ctype = "text/html; charset=utf-8";
        if method == "HEAD" {
            http_serve::respond_head_only(&mut stream, "200 OK", ctype, page.len() as u64, None);
        } else {
            http_serve::respond(&mut stream, "200 OK", ctype, page.as_bytes(), false);
        }
        return;
    }
    // Plan item B9: open the file BEFORE any response headers are written,
    // and take the size from the very handle that gets streamed. The old
    // order (metadata → headers → File::open inside the streaming helper)
    // left a window where the file vanished or got locked between the two:
    // the client received full 200/206 headers and a truncated body – a
    // broken media load instead of a clean 404.
    let mut f = match std::fs::File::open(&file) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("видео-сервер: {peer}: файл не открыт: {e}");
            http_serve::respond_simple(&mut stream, "404 Not Found", b"file is not available");
            return;
        }
    };
    let Ok(meta) = f.metadata() else {
        // Practically unreachable: metadata of an already-open handle.
        tracing::warn!("видео-сервер: {peer}: метаданные открытого файла не получены");
        http_serve::respond_simple(&mut stream, "404 Not Found", b"file is not available");
        return;
    };
    let total = meta.len();

    // Range: "bytes=start-end" | "bytes=start-" | "bytes=-suffix".
    // Plan item D9 (RFC 7233): syntax this server does not honor (a
    // non-`bytes=` unit, a comma-separated multi-range, unparseable
    // numbers) IGNORES the header – a full 200 follows; only a well-formed
    // but out-of-bounds range gets 416.
    let (start, end) = match range_header.as_deref() {
        Some(r) => match parse_range(r, total) {
            RangeSpec::Single(s, e) => (s, e),
            RangeSpec::Unsatisfiable => {
                tracing::info!("видео-сервер: {peer}: диапазон {r} вне файла (416)");
                http_serve::respond_head_only(
                    &mut stream,
                    "416 Range Not Satisfiable",
                    fctype,
                    0,
                    Some(&format!("bytes */{total}")),
                );
                return;
            }
            RangeSpec::Ignored => (0, total.saturating_sub(1)),
        },
        None => (0, total.saturating_sub(1)),
    };
    if total == 0 {
        // Empty file: a valid zero-length full response.
        http_serve::respond_head_only(&mut stream, "200 OK", fctype, 0, None);
        return;
    }

    let partial = start > 0 || end + 1 < total;
    let status = if partial {
        "206 Partial Content"
    } else {
        "200 OK"
    };
    let content_range = if partial {
        Some(format!("bytes {start}-{end}/{total}"))
    } else {
        None
    };
    let body_len = end - start + 1;
    // Headers first (HEAD sends these only), then the bytes. Plan item D8:
    // ONE formatter now – write_response_head with the extra_headers slot
    // for Accept-Ranges; the byte order is the old manual head's
    // (Accept-Ranges right after Content-Length, Content-Range after it).
    if let Err(e) = http_serve::write_response_head(
        &mut stream,
        status,
        fctype,
        body_len,
        false,
        content_range.as_deref(),
        Some("Accept-Ranges: bytes\r\n"),
    ) {
        tracing::warn!("видео-сервер: {peer}: заголовки не отправлены: {e}");
        return;
    }
    if method == "HEAD" {
        let _ = stream.flush();
        return;
    }
    tracing::info!("видео-сервер: {peer}: отдаю {status}, {body_len} байт");
    if stream_file(&mut stream, &peer, &mut f, start, body_len) {
        // Plan item D7: one viewing makes many ranged requests; the
        // success line must not crowd application lines out of the
        // 500-line ring buffer (the request log above stays info).
        tracing::debug!("видео-сервер: {peer}: передача завершена, {body_len} байт");
    }
}

/// Stream `body_len` bytes from the ALREADY-OPEN handle `f`, starting at
/// `start` (the caller opened it before writing the headers – plan item
/// B9); `true` = the whole body reached the socket. A client that
/// disconnects mid-stream (viewer window closed) ends the thread with a
/// write error – normal, logged at debug so a clean close can be told from
/// a broken transfer.
fn stream_file(
    stream: &mut TcpStream,
    peer: &str,
    f: &mut std::fs::File,
    start: u64,
    body_len: u64,
) -> bool {
    use std::io::Seek;
    if let Err(e) = f.seek(std::io::SeekFrom::Start(start)) {
        tracing::warn!("видео-сервер: {peer}: сдвиг к {start} не удался: {e}");
        return false;
    }
    let mut buf = vec![0u8; CHUNK];
    let mut remaining = body_len;
    while remaining > 0 {
        let n = match f.read(&mut buf[..remaining.min(CHUNK as u64) as usize]) {
            Ok(0) => {
                tracing::warn!("видео-сервер: {peer}: файл короче объявления на {remaining} байт");
                return false;
            }
            Err(e) => {
                tracing::warn!("видео-сервер: {peer}: ошибка чтения файла: {e}");
                return false;
            }
            Ok(n) => n,
        };
        if let Err(e) = stream.write_all(&buf[..n]) {
            // Expected: the player switches connections while buffering and
            // WebView2 cuts the socket on window close (os error 10054).
            // Normal behavior, not an error – debug keeps the log clean.
            tracing::debug!("видео-сервер: {peer}: клиент ушёл при передаче: {e}");
            return false;
        }
        remaining -= n as u64;
    }
    let _ = stream.flush();
    true
}

/// Outcome of parsing a `Range` header against `total` (RFC 7233, plan
/// item D9):
/// - [`RangeSpec::Single`] – a satisfiable range, honoured as 206;
/// - [`RangeSpec::Unsatisfiable`] – well-formed `bytes=` syntax but out of
///   bounds (start beyond the file, inverted bounds, zero-length suffix,
///   empty file): the caller answers 416 with `Content-Range: bytes */N`;
/// - [`RangeSpec::Ignored`] – syntax this server does not honour (a
///   non-`bytes=` unit, a comma-separated multi-range – multipart/byteranges
///   is deliberately unsupported – or unparseable numbers): per RFC 7233
///   §2.1/§3 the header is IGNORED and a full 200 is sent. (The old code
///   honoured the first comma-range as 206 and answered 416 for garbage
///   like `bytes=abc`.)
#[derive(Debug, PartialEq)]
enum RangeSpec {
    Single(u64, u64),
    Unsatisfiable,
    Ignored,
}

fn parse_range(range: &str, total: u64) -> RangeSpec {
    let Some(spec) = range.strip_prefix("bytes=") else {
        return RangeSpec::Ignored; // an unknown unit – ignore (D9)
    };
    let spec = spec.trim();
    if spec.is_empty() || spec.contains(',') {
        // "bytes=" alone, or a multi-range list – ignore (D9).
        return RangeSpec::Ignored;
    }
    if let Some(suffix) = spec.strip_prefix('-') {
        // "bytes=-N": the last N bytes.
        let n: u64 = match suffix.parse() {
            Ok(n) => n,
            Err(_) => return RangeSpec::Ignored,
        };
        if n == 0 || total == 0 {
            return RangeSpec::Unsatisfiable;
        }
        let start = total.saturating_sub(n);
        return RangeSpec::Single(start, total - 1);
    }
    let (a, b) = match spec.split_once('-') {
        Some(part) => part,
        None => return RangeSpec::Ignored, // "bytes=10" – no dash
    };
    let start: u64 = match a.trim().parse() {
        Ok(v) => v,
        Err(_) => return RangeSpec::Ignored,
    };
    if start >= total {
        return RangeSpec::Unsatisfiable;
    }
    let end = match b.trim() {
        "" => total - 1,
        s => match s.parse::<u64>() {
            Ok(e) => e.min(total - 1),
            Err(_) => return RangeSpec::Ignored,
        },
    };
    if end < start {
        return RangeSpec::Unsatisfiable;
    }
    RangeSpec::Single(start, end)
}

/// Wall-clock budget for the ffmpeg size probe (plan item B10). A healthy
/// local file answers in well under a second; a corrupted file or a
/// stalled disk can hang ffmpeg forever.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Real frame size of the video in `path`, via the bundled ffmpeg:
/// `ffmpeg -hide_banner -i <file>` prints the stream info to stderr and
/// exits with an error code (no output file given) – only stderr matters.
/// `None` for audio files (no video stream), a missing ffmpeg or an
/// unreadable file; the viewer then keeps its default window size.
///
/// The wait is BOUNDED (plan item B10, `shell_execute_bounded` pattern):
/// an unbounded `cmd.output()` let a hung ffmpeg keep the probe thread
/// blocked forever, so the viewer window never opened and the «смотреть»
/// click looked dead. On timeout the ffmpeg tree is killed and `None`
/// returned – the viewer then opens at the default 960×540 size.
pub fn probe_video_size(path: &Path) -> Option<(u32, u32)> {
    let ffmpeg = crate::download::which(Path::new("ffmpeg"))?;
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-i"]).arg(path);
    // prepare(): pipes both stdios (only stderr is read) + CREATE_NO_WINDOW.
    crate::process::prepare(&mut cmd);
    let child = cmd.spawn().ok()?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // A reader thread owns the child so the pipes are drained; on
        // timeout the parent kills the tree and the send below just fails.
        let _ = tx.send(child.wait_with_output());
    });
    let out = match rx.recv_timeout(PROBE_TIMEOUT) {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            tracing::warn!("видео-сервер: зонд размера не удался: {e}");
            return None;
        }
        Err(_) => {
            tracing::warn!(
                "видео-сервер: зонд размера завис (>{} c), процесс уничтожен",
                PROBE_TIMEOUT.as_secs()
            );
            crate::process::kill_tree(pid);
            return None;
        }
    };
    let text = String::from_utf8_lossy(&out.stderr);
    // Line like: "Stream #0:0[0x1](und): Video: h264 (High) (avc1 / …),
    // yuv420p(…), 1920x1080 […]" – the first WxH pair on it is the frame.
    let line = text.lines().find(|l| l.contains("Video:"))?;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let w_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let w: u32 = line[w_start..i].parse().ok()?;
        if i >= bytes.len() || bytes[i] != b'x' {
            continue;
        }
        i += 1;
        let h_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let h: u32 = line[h_start..i].parse().ok()?;
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

/// The viewer's main-frame document: a minimal HTML page embedding the open
/// file in a native player element (`tag` is `video` or `audio`). The src is
/// the fixed `/file` path, so nothing needs escaping; the dark background
/// matches the app theme. `controls` keeps the player operable even if
/// autoplay were ever blocked by the environment.
fn player_page(tag: &str) -> String {
    format!(
        "<!doctype html>\n\
         <html lang=\"ru\">\n\
         <head>\n\
         <meta charset=\"utf-8\">\n\
         <title>Просмотр видео</title>\n\
         <style>\n\
         html, body {{ margin: 0; height: 100%; background: #141414; }}\n\
         body {{ display: flex; align-items: center; justify-content: center; }}\n\
         {tag} {{ max-width: 100%; max-height: 100%; background: #000; }}\n\
         audio {{ width: 92%; }}\n\
         </style>\n\
         </head>\n\
         <body>\n\
         <{tag} controls autoplay src=\"/file\"></{tag}>\n\
         </body>\n\
         </html>\n"
    )
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("m4a") => "audio/mp4",
        Some("mp3") => "audio/mpeg",
        Some("mkv") => "video/x-matroska",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The socket tests share the process-wide server statics (CURRENT /
    /// PORT / SPAWNED), so they must not run at the same time.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parse_range_variants() {
        assert_eq!(parse_range("bytes=0-", 100), RangeSpec::Single(0, 99));
        assert_eq!(parse_range("bytes=10-19", 100), RangeSpec::Single(10, 19));
        assert_eq!(parse_range("bytes=50-", 100), RangeSpec::Single(50, 99));
        assert_eq!(parse_range("bytes=-20", 100), RangeSpec::Single(80, 99));
        // end beyond the file is clamped.
        assert_eq!(parse_range("bytes=10-200", 100), RangeSpec::Single(10, 99));
        // well-formed but out of bounds -> 416.
        assert_eq!(parse_range("bytes=150-", 100), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=20-10", 100), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 100), RangeSpec::Unsatisfiable);
        // Plan item D9 (RFC 7233): unparseable / unsupported syntax makes
        // the server IGNORE the Range header (full 200) – the old code
        // answered 416 for garbage and honoured the first comma-range.
        assert_eq!(parse_range("bytes=abc", 100), RangeSpec::Ignored);
        assert_eq!(parse_range("bytes=10-xyz", 100), RangeSpec::Ignored);
        assert_eq!(parse_range("bytes=10", 100), RangeSpec::Ignored);
        assert_eq!(parse_range("items=0-1", 100), RangeSpec::Ignored);
        assert_eq!(parse_range("bytes=0-10,20-30", 100), RangeSpec::Ignored);
    }

    #[test]
    fn content_type_by_extension() {
        assert_eq!(content_type(Path::new("a.mp4")), "video/mp4");
        assert_eq!(content_type(Path::new("a.WEBM")), "video/webm");
        assert_eq!(content_type(Path::new("a.m4a")), "audio/mp4");
        assert_eq!(content_type(Path::new("a.mp3")), "audio/mpeg");
        assert_eq!(content_type(Path::new("a.mkv")), "video/x-matroska");
        assert_eq!(content_type(Path::new("a.txt")), "application/octet-stream");
    }

    /// End-to-end over real loopback sockets: a range GET, a full GET and
    /// the 404 once the file is closed. The server binds 127.0.0.1:0, so
    /// the test needs no fixed port.
    #[test]
    fn serves_range_full_and_404() {
        let _guard = TEST_LOCK.lock();
        let dir = std::env::temp_dir().join("gimma_vid_video_server_test");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("clip.mp4");
        std::fs::write(&file, b"0123456789").unwrap();

        let port = ensure_running().expect("bind loopback");
        set_file(Some(&file));

        let resp = request(
            port,
            "GET /file HTTP/1.1\r\nHost: t\r\nRange: bytes=2-5\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 206"), "{resp}");
        assert!(resp.contains("Content-Range: bytes 2-5/10"), "{resp}");
        // Plan item D8: Accept-Ranges survives the move to the shared
        // formatter (the video contract).
        assert!(resp.contains("Accept-Ranges: bytes"), "{resp}");
        assert!(resp.ends_with("2345"), "{resp}");

        let resp = request(port, "GET /file HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("Accept-Ranges: bytes"), "{resp}");
        assert!(resp.ends_with("0123456789"), "{resp}");

        // `/` is the player page, not the media bytes (module doc).
        let resp = request(port, "GET / HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("Content-Type: text/html"), "{resp}");
        assert!(
            resp.contains("<video controls autoplay src=\"/file\">"),
            "{resp}"
        );

        // No file set – every request is 404 (the surface disappears with
        // the viewer window).
        set_file(None);
        let resp = request(port, "GET /file HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");
        let resp = request(port, "GET / HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");

        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Audio files get an <audio> player on `/` instead of <video>.
    #[test]
    fn root_page_uses_audio_tag_for_audio_files() {
        let _guard = TEST_LOCK.lock();
        let dir = std::env::temp_dir().join("gimma_vid_video_server_test_audio");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("song.mp3");
        std::fs::write(&file, b"ID3 fake").unwrap();
        let port = ensure_running().expect("bind loopback");
        set_file(Some(&file));
        let resp = request(port, "GET / HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(
            resp.contains("<audio controls autoplay src=\"/file\">"),
            "{resp}"
        );
        set_file(None);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    /// Regression (CONNECTION_ABORTED, diagnosed 2026-12-27): a file far
    /// larger than the socket buffer, served to a client that stalls before
    /// reading. The accepted stream must be BLOCKING – on a non-blocking
    /// socket the first write past the full send buffer fails with
    /// WSAEWOULDBLOCK (10035) instead of waiting, the transfer dies
    /// mid-body, and the browser sees an aborted connection. The client
    /// must still receive every byte, intact.
    #[test]
    fn serves_large_file_to_a_stalled_reader() {
        let _guard = TEST_LOCK.lock();
        let dir = std::env::temp_dir().join("gimma_vid_video_server_test_big");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("big.mp4");
        // 16 MiB, byte i = (i % 251) – far beyond any socket buffer (the real
        // failure filled it within ~1 ms of a 33 MB write), and the pattern
        // exposes any truncation or corruption.
        let size = 16 * 1024 * 1024usize;
        {
            let mut f = std::fs::File::create(&file).unwrap();
            let mut base = 0usize;
            while base < size {
                let n = (size - base).min(64 * 1024);
                let buf: Vec<u8> = (base..base + n).map(|i| (i % 251) as u8).collect();
                std::io::Write::write_all(&mut f, &buf).unwrap();
                base += n;
            }
        }

        let port = ensure_running().expect("bind loopback");
        set_file(Some(&file));

        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        std::io::Write::write_all(&mut s, b"GET /file HTTP/1.1\r\nHost: t\r\n\r\n").unwrap();
        // Stall: the server fills the kernel send buffer while nobody reads.
        std::thread::sleep(Duration::from_millis(300));
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut s, &mut out).unwrap();

        let head_end = out
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("response head")
            + 4;
        assert!(
            out.starts_with(b"HTTP/1.1 200"),
            "unexpected head: {:?}",
            String::from_utf8_lossy(&out[..head_end.min(out.len())])
        );
        let body = &out[head_end..];
        assert_eq!(body.len(), size, "body truncated");
        for (i, &b) in body.iter().enumerate() {
            assert_eq!(b, (i % 251) as u8, "body corrupted at byte {i}");
        }

        set_file(None);
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }

    fn request(port: u16, req: &str) -> String {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.write_all(req.as_bytes()).unwrap();
        // The server closes the connection after the response.
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// F8: an isolated 10-byte clip in a fresh temp dir (the dir is
    /// removed first – a stale one from a failed run must not confuse
    /// the test).
    fn temp_clip(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gimma_vid_video_server_test_{tag}_{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.mp4");
        std::fs::write(&file, b"0123456789").unwrap();
        file
    }

    /// Splits a response into head and body at the first blank line.
    fn head_body(resp: &str) -> (&str, &str) {
        resp.split_once("\r\n\r\n")
            .unwrap_or_else(|| panic!("no blank line in response: {resp:?}"))
    }

    /// F8: the server answers GET/HEAD only – anything else (POST, PUT…)
    /// gets 405 BEFORE the path is even looked at.
    #[test]
    fn non_get_head_methods_get_405() {
        let _guard = TEST_LOCK.lock();
        let file = temp_clip("post");
        let port = ensure_running().expect("bind loopback");
        set_file(Some(&file));
        let resp = request(
            port,
            "POST /file HTTP/1.1\r\nHost: t\r\nContent-Length: 0\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 405"), "{resp}");
        let (_head, body) = head_body(&resp);
        assert_eq!(body, "method not allowed");
        set_file(None);
        std::fs::remove_dir_all(file.parent().unwrap()).ok();
    }

    /// F8: HEAD sends the SAME headers as GET (status, lengths, ranges)
    /// but NO body bytes – for all three answered paths.
    #[test]
    fn head_requests_send_headers_only() {
        let _guard = TEST_LOCK.lock();
        let file = temp_clip("head");
        let port = ensure_running().expect("bind loopback");
        set_file(Some(&file));

        // /file – 200 with the real length, zero body.
        let resp = request(port, "HEAD /file HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("Content-Length: 10"), "{resp}");
        assert!(head_body(&resp).1.is_empty(), "HEAD sent a body: {resp}");

        // /file with Range – 206 headers, still no body.
        let resp = request(
            port,
            "HEAD /file HTTP/1.1\r\nHost: t\r\nRange: bytes=2-5\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 206"), "{resp}");
        assert!(resp.contains("Content-Range: bytes 2-5/10"), "{resp}");
        assert!(head_body(&resp).1.is_empty(), "HEAD sent a body: {resp}");

        // `/` – the player page headers (video tag file), no body.
        let resp = request(port, "HEAD / HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("Content-Type: text/html"), "{resp}");
        assert!(head_body(&resp).1.is_empty(), "HEAD sent a body: {resp}");

        set_file(None);
        std::fs::remove_dir_all(file.parent().unwrap()).ok();
    }

    /// F8: a well-formed but out-of-bounds Range gets 416 WITH the
    /// `bytes */<total>` notice – the player relies on it to stop
    /// re-requesting past the end.
    #[test]
    fn range_beyond_eof_gets_416() {
        let _guard = TEST_LOCK.lock();
        let file = temp_clip("range416");
        let port = ensure_running().expect("bind loopback");
        set_file(Some(&file));
        let resp = request(
            port,
            "GET /file HTTP/1.1\r\nHost: t\r\nRange: bytes=100-\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 416"), "{resp}");
        assert!(resp.contains("Content-Range: bytes */10"), "{resp}");
        set_file(None);
        std::fs::remove_dir_all(file.parent().unwrap()).ok();
    }

    /// F8: an empty file is a valid zero-length 200 – not a 404 and not a
    /// range error.
    #[test]
    fn empty_file_gets_zero_length_200() {
        let _guard = TEST_LOCK.lock();
        let dir = std::env::temp_dir().join(format!(
            "gimma_vid_video_server_test_empty_{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("empty.mp4");
        std::fs::write(&file, b"").unwrap();
        let port = ensure_running().expect("bind loopback");
        set_file(Some(&file));
        let resp = request(port, "GET /file HTTP/1.1\r\nHost: t\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.contains("Content-Length: 0"), "{resp}");
        assert!(head_body(&resp).1.is_empty());
        set_file(None);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// F8 (plan item D10): a head over the 8 KiB cap is parsed LENIENTLY
    /// – everything read so far is used as-is. A valid request line still
    /// serves the file; a garbage first line falls through to 405. The
    /// client sends a truncated head (no `\r\n\r\n` ever arrives) and
    /// reads the response, so `Oversized` is hit deterministically.
    #[test]
    fn oversized_head_is_parsed_leniently() {
        use std::io::{Read, Write};
        let _guard = TEST_LOCK.lock();
        let file = temp_clip("oversized");
        let port = ensure_running().expect("bind loopback");
        set_file(Some(&file));

        // Valid first line, head over the cap, no terminating blank line.
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let req = format!(
            "GET /file HTTP/1.1\r\nHost: t\r\nX-Pad: {}\r\n",
            "a".repeat(9000)
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        let resp = String::from_utf8_lossy(&out).into_owned();
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(head_body(&resp).1.ends_with("0123456789"), "{resp}");

        // Garbage first line over the cap: empty method -> 405.
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let req = format!("garbage {}", "b".repeat(9000));
        s.write_all(req.as_bytes()).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        let resp = String::from_utf8_lossy(&out).into_owned();
        assert!(resp.starts_with("HTTP/1.1 405"), "{resp}");

        set_file(None);
        std::fs::remove_dir_all(file.parent().unwrap()).ok();
    }
}
