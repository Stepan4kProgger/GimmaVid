//! Local HTTP server for the browser extension.
//!
//! Mirrors the REST API of the Java version (Spring Boot, `server.port=8080`):
//!   POST /api/download        — body `{url, cookies}` and/or the
//!                               `X-YouTube-Cookies` header (the one the
//!                               extension actually sends);
//!   GET  /api/download/health — "OK";
//!   GET  /api/download/version— yt-dlp version.
//! CORS is open for `/api/**` (analog of `WebConfig.java`), otherwise fetch
//! from the extension would not pass. We listen on 127.0.0.1 only — unlike
//! the Java version, which by default bound 0.0.0.0. Additionally
//! `POST /api/download` is protected by an Origin filter (`origin_allowed`):
//! requests from foreign websites and from other extensions are rejected
//! with 403; only the pinned extension ID is accepted.

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{download, state::AppState};

const MAX_BODY: usize = 1024 * 1024; // the cookie string should not be gigantic
const READ_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize)]
struct DownloadRequest {
    url: String,
    #[serde(default)]
    cookies: Option<String>,
}

/// Response shape like the Java `DownloadResponse` (+ `id` for correlation with the UI).
#[derive(Serialize)]
struct DownloadResponse {
    success: bool,
    message: String,
    #[serde(rename = "outputPath")]
    output_path: Option<String>,
    filename: Option<String>,
    error: Option<String>,
    id: Option<String>,
}

impl DownloadResponse {
    fn ok(message: impl Into<String>, id: String, dir: &str) -> Self {
        Self {
            success: true,
            message: message.into(),
            output_path: Some(dir.to_string()),
            filename: None,
            error: None,
            id: Some(id),
        }
    }
    fn err(message: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            output_path: None,
            filename: None,
            error: Some(error.into()),
            id: None,
        }
    }
}

/// Starts the listener in a background thread. On a failed bind it just
/// logs — the application keeps working without extension support.
///
/// Returns the stop flag: the UI can shut the server down by setting it to
/// true (the thread will notice on the next iteration and exit by itself).
pub fn start(state: Arc<AppState>, port: u16) -> Option<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    let addr = format!("127.0.0.1:{port}");
    let stop_thread = Arc::clone(&stop);
    let state_thread = Arc::clone(&state);
    std::thread::Builder::new()
        .name("extension-server".into())
        .spawn(move || {
            let listener = match TcpListener::bind(&addr) {
                Ok(l) => l,
                Err(e) => {
                    tracing::error!("сервер расширений: не удалось занять {addr}: {e}");
                    return;
                }
            };
            // Non-blocking accept: check the stop flag every 150 ms.
            listener.set_nonblocking(true).ok();
            *state_thread.extension_server.lock() = Some(addr.clone());
            tracing::info!("сервер расширений слушает {addr}");
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _peer)) => {
                        let st = Arc::clone(&state_thread);
                        std::thread::spawn(move || handle_conn(s, &st));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    Err(e) => {
                        tracing::warn!("сервер расширений: accept: {e}");
                        std::thread::sleep(Duration::from_millis(150));
                    }
                }
            }
            *state_thread.extension_server.lock() = None;
            tracing::info!("сервер расширений остановлен");
        })
        .ok()
        .map(|_| stop)
}

fn handle_conn(mut stream: TcpStream, state: &Arc<AppState>) {
    stream.set_read_timeout(Some(READ_TIMEOUT)).ok();
    let Some(req) = read_request(&mut stream) else {
        return;
    };
    let (method, path, headers, body) = req;

    // CORS preflight from the extension
    if method == "OPTIONS" {
        respond(&mut stream, "204 No Content", "text/plain", b"");
        return;
    }

    let (status, ctype, payload) = match (method.as_str(), path.split('?').next().unwrap_or("")) {
        ("GET", "/api/download/health") => ("200 OK", "text/plain; charset=utf-8", "OK".as_bytes().to_vec()),
        ("GET", "/api/download/version") => {
            let mut v = state.yt_dlp_version.lock().clone();
            if v.is_none() {
                let cfg = state.config.read().clone();
                let s = download::version_string(&cfg.yt_dlp_path, "yt-dlp");
                *state.yt_dlp_version.lock() = Some(s.clone());
                v = Some(s);
            }
            ("200 OK", "text/plain; charset=utf-8", v.unwrap_or_default().into_bytes())
        }
        ("POST", "/api/download") => {
            // Origin filter: only the extension (or a local client without
            // Origin) may silently start a download on the user's computer,
            // not any website open in the browser.
            if !origin_allowed(headers.get("origin")) {
                tracing::warn!(
                    "отклонён POST /api/download: чужой Origin: {:?}",
                    headers.get("origin")
                );
                let payload = serde_json::to_vec(&DownloadResponse::err(
                    "forbidden origin",
                    "запросы принимаются только от расширения GimmaVid или локальных клиентов",
                ))
                .unwrap_or_default();
                ("403 Forbidden", "application/json; charset=utf-8", payload)
            } else {
                handle_download(state, &headers, &body)
            }
        }
        _ => (
            "404 Not Found",
            "application/json; charset=utf-8",
            serde_json::to_vec(&DownloadResponse::err("not found", "unknown endpoint"))
                .unwrap_or_default(),
        ),
    };
    respond(&mut stream, status, ctype, &payload);
}

// Extension ID pinned via the `key` field in Extension/manifest.json: the key
// makes the ID of an unpacked extension stable (it no longer depends on the
// folder path), so it can be pinned safely. If the key ever changes, this
// constant and the manifest must be updated together.
const ALLOWED_EXTENSION_ID: &str = "paffhlhbpbepehmigibkfkfmgaejegic";

/// Whether the Origin of a download request is allowed.
///
/// Accepted:
/// - a missing Origin header — local clients (curl, tests; a website cannot
///   send a cross-origin POST without Origin, the browser always adds it);
/// - `chrome-extension://<ALLOWED_EXTENSION_ID>` — the GimmaVid extension;
/// - `moz-extension://…` — the Firefox build (its extension ID is a per-profile
///   UUID that cannot be pinned in advance, so Firefox stays open).
///
/// Rejected:
/// - any `http(s)://…` — a request from a webpage: a site must not be able to
///   silently add a download to the user's computer;
/// - any other `chrome-extension://<id>` — a foreign extension must not be able
///   to silently queue downloads on the user's machine either.
fn origin_allowed(origin: Option<&String>) -> bool {
    match origin {
        None => true,
        Some(o) => {
            let o = o.trim();
            match o.strip_prefix("chrome-extension://") {
                Some(id) => id == ALLOWED_EXTENSION_ID,
                None => o.starts_with("moz-extension://"),
            }
        }
    }
}

fn handle_download(
    state: &Arc<AppState>,
    headers: &HashMap<String, String>,
    body: &[u8],
) -> (&'static str, &'static str, Vec<u8>) {
    let req: DownloadRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => {
            let payload = serde_json::to_vec(&DownloadResponse::err(
                "invalid JSON body",
                format!("{e}"),
            ))
            .unwrap_or_default();
            return ("400 Bad Request", "application/json; charset=utf-8", payload);
        }
    };

    let url = req.url.trim().to_string();
    if url.is_empty() {
        let payload =
            serde_json::to_vec(&DownloadResponse::err("url is required", "empty url")).unwrap();
        return ("400 Bad Request", "application/json; charset=utf-8", payload);
    }

    // Cookies: the X-YouTube-Cookies header takes precedence when the body
    // is empty (exactly like in YtDlpController.downloadVideo).
    let header_cookies = headers
        .get("x-youtube-cookies")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let body_cookies = req.cookies.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let cookies = header_cookies.or(body_cookies).map(str::to_string);

    let dir = state.config.read().directory.clone();
    let has_cookies = cookies.is_some();
    if has_cookies {
        *state.extension_cookies.lock() = Some(chrono::Local::now());
    }
    let id = download::start(Arc::clone(state), url.clone(), cookies);
    // Toast in the UI: the user must see that the extension worked.
    state.notify(format!("Получено от расширения: {url}"), true);
    tracing::info!(
        "загрузка из расширения: {id} (куки: {})",
        if has_cookies { "есть" } else { "нет" }
    );
    let payload = serde_json::to_vec(&DownloadResponse::ok(
        "Загрузка добавлена в очередь",
        id.to_string(),
        &dir.to_string_lossy(),
    ))
    .unwrap_or_default();
    ("200 OK", "application/json; charset=utf-8", payload)
}

/// Reads an HTTP/1.1 request: request line, headers, and body by Content-Length.
fn read_request(stream: &mut TcpStream) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_BODY {
            return None;
        }
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut parts = lines.next()?.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY {
        return None;
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }
    body.truncate(content_length);

    Some((method, path, headers, body))
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: *\r\n\
         Access-Control-Max-Age: 3600\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}