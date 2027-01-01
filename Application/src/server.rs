//! Local HTTP server for the browser extension.
//!
//! Mirrors the REST API of the Java version (Spring Boot, `server.port=8080`):
//!   POST /api/download        – body `{url, cookies}` and/or the
//!                               `X-YouTube-Cookies` header (the one the
//!                               extension actually sends);
//!   GET  /api/download/health – "OK";
//!   GET  /api/download/version– yt-dlp version.
//! CORS is open for `/api/**` (analog of `WebConfig.java`), otherwise fetch
//! from the extension would not pass. We listen on 127.0.0.1 only – unlike
//! the Java version, which by default bound 0.0.0.0. Additionally
//! `POST /api/download` is protected by an Origin filter (`origin_allowed`):
//! requests from foreign websites and from other extensions are rejected
//! with 403; only the pinned extension ID is accepted.

use std::{
    collections::HashMap,
    net::{TcpListener, TcpStream},
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    download, http_serve,
    state::{AppState, VersionSlot},
};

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

/// Starts the listener in a background thread. On a failed bind (B7) the
/// thread publishes the reason via `ExtensionServerControl::set_bind_error`
/// and toasts it – the UI then shows «Сервер не запущен: порт … занят»
/// instead of the plain «Сервер выключен» under an enabled checkbox; the
/// application keeps working without extension support.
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
                    // B7: a failed bind used to be log-only – the UI kept
                    // showing «Сервер выключен» under an ENABLED checkbox
                    // (a dead end for the elderly user, and the extension
                    // only saw connection refused). Publish the reason for
                    // the status label and toast it right away.
                    tracing::error!("сервер расширений: не удалось занять {addr}: {e}");
                    let msg = format!("порт {port} занят");
                    state_thread
                        .extension_server
                        .set_bind_error(Some(msg.clone()));
                    state_thread.notify(
                        format!(
                            "Сервер расширений не запущен: {msg}. \
                             Попробуйте другой порт в настройках расширения."
                        ),
                        false,
                    );
                    return;
                }
            };
            // Blocking accept + shutdown watchdog (http_serve): the old
            // 150 ms non-blocking poll delayed both connections and the
            // stop switch; the watchdog self-connects to wake `accept()`.
            state_thread.extension_server.set_bind_error(None);
            state_thread.extension_server.set_addr(Some(addr.clone()));
            tracing::info!("сервер расширений слушает {addr}");
            http_serve::serve_connections(
                &listener,
                Some(Arc::clone(&stop_thread)),
                "сервер расширений",
                |s| {
                    // Thread-per-connection is intentional (one local
                    // extension client); do not change it.
                    let st = Arc::clone(&state_thread);
                    std::thread::spawn(move || handle_conn(s, &st));
                },
            );
            // B6: clear ONLY our own address – on a port change the NEW
            // server may already have published a different one, and an
            // unconditional set_addr(None) here would wipe it.
            state_thread.extension_server.clear_addr_if(&addr);
            tracing::info!("сервер расширений остановлен");
        })
        .ok()
        .map(|_| stop)
}

fn handle_conn(mut stream: TcpStream, state: &Arc<AppState>) {
    stream.set_read_timeout(Some(READ_TIMEOUT)).ok();
    // Head reader parameters as before: 8 KiB initial buffer, 4 KiB read
    // chunks, the 1 MiB body limit doubling as the head cap.
    let opts = http_serve::HeadOptions {
        initial_capacity: 8192,
        tmp_chunk: 4096,
        max_head_bytes: MAX_BODY,
    };
    let (method, path, headers, rest) = match http_serve::read_head(&mut stream, opts) {
        http_serve::HeadOutcome::Complete { head, rest } => {
            match http_serve::parse_request_head(&String::from_utf8_lossy(&head)) {
                Some(h) => (h.method, h.path, h.headers, rest),
                // Malformed request line – drop the connection silently,
                // exactly like the old read_request did.
                None => return,
            }
        }
        // EOF / read error / oversized head: silent drop, as before.
        http_serve::HeadOutcome::Eof
        | http_serve::HeadOutcome::Failed(_)
        | http_serve::HeadOutcome::Oversized(_) => return,
    };

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY {
        return;
    }
    // Truncated body check (the old code broke on EOF/error and then
    // truncated the short buffer, silently accepting a partial
    // JSON/cookie payload): a body shorter than declared is a 400.
    let Some(body) = http_serve::read_body(&mut stream, rest, content_length, 4096) else {
        tracing::warn!(
            "сервер расширений: тело запроса получено не полностью (ожидано {} байт) – 400",
            content_length
        );
        let payload = serde_json::to_vec(&DownloadResponse::err(
            "truncated body",
            "тело запроса получено не полностью",
        ))
        .unwrap_or_default();
        http_serve::respond(
            &mut stream,
            "400 Bad Request",
            "application/json; charset=utf-8",
            &payload,
            true,
        );
        return;
    };

    // CORS preflight from the extension
    if method == "OPTIONS" {
        http_serve::respond(&mut stream, "204 No Content", "text/plain", b"", true);
        return;
    }

    let (status, ctype, payload) = match (method.as_str(), path.split('?').next().unwrap_or("")) {
        ("GET", "/api/download/health") => (
            "200 OK",
            "text/plain; charset=utf-8",
            "OK".as_bytes().to_vec(),
        ),
        ("GET", "/api/download/version") => {
            let mut v = state.versions.get(VersionSlot::YtDlp);
            if v.is_none() {
                let cfg = state.config.read().clone();
                let s = download::version_string(&cfg.yt_dlp_path, download::BinKind::YtDlp);
                state.versions.set(VersionSlot::YtDlp, Some(s.clone()));
                v = Some(s);
            }
            (
                "200 OK",
                "text/plain; charset=utf-8",
                v.unwrap_or_default().into_bytes(),
            )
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
    // Plan item D12: the CORS block stays on the NON-GET responses (the
    // extension's JSON fetch for POST /api/download and its 403/404
    // answers); the two GET endpoints (health, version) no longer send it.
    // The extension reaches them from the background service worker, whose
    // manifest host_permissions (http://127.0.0.1/*) are CORS-exempt – so
    // dropping the block removes a fingerprinting handle for foreign
    // websites: they can still trigger the one-shot `yt-dlp --version`
    // spawn (cached afterwards), but no longer READ its answer
    // cross-origin.
    let cors = method != "GET";
    http_serve::respond(&mut stream, status, ctype, &payload, cors);
}

// Extension ID pinned via the `key` field in Extension/manifest.json: the key
// makes the ID of an unpacked extension stable (it no longer depends on the
// folder path), so it can be pinned safely. If the key ever changes, this
// constant and the manifest must be updated together.
const ALLOWED_EXTENSION_ID: &str = "paffhlhbpbepehmigibkfkfmgaejegic";

/// Whether the Origin of a download request is allowed.
///
/// Accepted:
/// - a missing Origin header – local clients (curl, tests; a website cannot
///   send a cross-origin POST without Origin, the browser always adds it);
/// - `chrome-extension://<ALLOWED_EXTENSION_ID>` – the GimmaVid extension;
/// - `moz-extension://…` – the Firefox build (its extension ID is a per-profile
///   UUID that cannot be pinned in advance, so Firefox stays open).
///
/// Rejected:
/// - any `http(s)://…` – a request from a webpage: a site must not be able to
///   silently add a download to the user's computer;
/// - any other `chrome-extension://<id>` – a foreign extension must not be able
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
            let payload =
                serde_json::to_vec(&DownloadResponse::err("invalid JSON body", format!("{e}")))
                    .unwrap_or_default();
            return (
                "400 Bad Request",
                "application/json; charset=utf-8",
                payload,
            );
        }
    };

    let url = req.url.trim().to_string();
    if url.is_empty() {
        // Serialization of this flat struct cannot fail in practice; if it
        // ever did, fall back to an empty body like the sibling paths do –
        // the 400 status line alone still rejects the request.
        let payload = serde_json::to_vec(&DownloadResponse::err("url is required", "empty url"))
            .unwrap_or_default();
        return (
            "400 Bad Request",
            "application/json; charset=utf-8",
            payload,
        );
    }

    let cookies = merge_cookies(headers, &req);

    let dir = state.config.read().directory.clone();
    let has_cookies = cookies.is_some();
    if has_cookies {
        state.extension_server.note_cookies();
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

/// Cookies: the `X-YouTube-Cookies` header takes precedence over the body's
/// `cookies` (exactly like in YtDlpController.downloadVideo); a
/// whitespace-only value counts as absent. Pure – plan F2 contract tests
/// below cover the precedence matrix.
fn merge_cookies(headers: &HashMap<String, String>, req: &DownloadRequest) -> Option<String> {
    let header_cookies = headers
        .get("x-youtube-cookies")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let body_cookies = req
        .cookies
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    header_cookies.or(body_cookies).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::history::History;
    use std::io::{Read, Write};
    use std::net::Shutdown;

    /// Lightweight in-memory AppState for the contract tests: no I/O and no
    /// threads inside. Tests NEVER send a request that reaches
    /// `download::start` (it would spawn yt-dlp) – every 400/403/drop path
    /// returns before that point.
    fn test_state() -> Arc<AppState> {
        Arc::new(AppState::new(Config::default(), History::default()))
    }

    // ---------- F1: origin_allowed – the security boundary ----------

    fn origin(v: &str) -> bool {
        let owned = v.to_string();
        origin_allowed(Some(&owned))
    }

    #[test]
    fn origin_allowed_accepts_local_pinned_and_firefox() {
        // No Origin – a local client (curl, tests). A cross-origin website
        // POST always carries Origin, so this is not a hole.
        assert!(origin_allowed(None));
        // The pinned GimmaVid extension.
        assert!(origin(&format!(
            "chrome-extension://{ALLOWED_EXTENSION_ID}"
        )));
        // Firefox stays open: its ID is a per-profile UUID that cannot be
        // pinned in advance.
        assert!(origin(
            "moz-extension://12345678-1234-1234-1234-123456789abc"
        ));
        // Surrounding whitespace does not change the verdict.
        assert!(origin(&format!(
            "  chrome-extension://{ALLOWED_EXTENSION_ID}  "
        )));
    }

    #[test]
    fn origin_allowed_rejects_websites_and_foreign_extensions() {
        // A foreign chrome extension must not queue downloads silently.
        assert!(!origin(
            "chrome-extension://aabadfbddeadbeefdeadbeefdeadbeef"
        ));
        // Any webpage (http/https) is rejected – the core of the boundary.
        assert!(!origin("http://example.com"));
        assert!(!origin("https://www.youtube.com"));
        // Sandboxed iframe / data: leak.
        assert!(!origin("null"));
        // An empty Origin is not a local client.
        assert!(!origin(""));
        // Scheme case matters (strip_prefix is case-sensitive): uppercase
        // variants fall through to the moz branch and are rejected.
        assert!(!origin(&format!(
            "Chrome-Extension://{ALLOWED_EXTENSION_ID}"
        )));
        assert!(!origin("MOZ-EXTENSION://anything"));
    }

    #[test]
    fn origin_allowed_id_traps() {
        // Suffix trap: "<pinned ID>.evil.com" must NOT pass as the pinned ID.
        assert!(!origin(&format!(
            "chrome-extension://{ALLOWED_EXTENSION_ID}.evil.com"
        )));
        // Prefix trap: a foreign id that merely CONTAINS the pinned one.
        assert!(!origin(&format!(
            "chrome-extension://x{ALLOWED_EXTENSION_ID}"
        )));
        // Case trap: uppercase hex is a different id.
        assert!(!origin(&format!(
            "chrome-extension://{}",
            ALLOWED_EXTENSION_ID.to_uppercase()
        )));
        // The moz prefix must be exact.
        assert!(!origin("moz-extensionx://id"));
    }

    // ---------- F2: handle_download contract ----------

    fn headers_with(cookies: &str) -> HashMap<String, String> {
        let mut m = HashMap::new();
        if !cookies.is_empty() {
            m.insert("x-youtube-cookies".to_string(), cookies.to_string());
        }
        m
    }

    fn request_json(url: &str, cookies: Option<&str>) -> Vec<u8> {
        match cookies {
            Some(c) => format!("{{\"url\": \"{url}\", \"cookies\": \"{c}\"}}").into_bytes(),
            None => format!("{{\"url\": \"{url}\"}}").into_bytes(),
        }
    }

    #[test]
    fn merge_cookies_header_wins_over_body() {
        let url = "https://www.youtube.com/watch?v=x";
        let req_with_body: DownloadRequest =
            serde_json::from_slice(&request_json(url, Some("SID=body"))).unwrap();
        let req_blank_body: DownloadRequest =
            serde_json::from_slice(&request_json(url, Some("   "))).unwrap();
        let req_no_body: DownloadRequest =
            serde_json::from_slice(&request_json(url, None)).unwrap();
        // Header wins over a non-empty body.
        assert_eq!(
            merge_cookies(&headers_with("SAPISID=hdr"), &req_with_body).as_deref(),
            Some("SAPISID=hdr")
        );
        // Header only (the body has no cookies field).
        assert_eq!(
            merge_cookies(&headers_with("SAPISID=hdr"), &req_no_body).as_deref(),
            Some("SAPISID=hdr")
        );
        // Whitespace-only header falls back to the body.
        assert_eq!(
            merge_cookies(&headers_with("   "), &req_with_body).as_deref(),
            Some("SID=body")
        );
        // Both sides whitespace-only / empty → None.
        assert_eq!(
            merge_cookies(&headers_with("  "), &req_blank_body).as_deref(),
            None
        );
        assert_eq!(
            merge_cookies(&headers_with(""), &req_no_body).as_deref(),
            None
        );
        // Both sides are trimmed.
        assert_eq!(
            merge_cookies(&headers_with("  SAPISID=hdr  "), &req_no_body).as_deref(),
            Some("SAPISID=hdr")
        );
    }

    #[test]
    fn handle_download_rejects_bad_requests() {
        let state = test_state();
        let empty_headers: HashMap<String, String> = HashMap::new();
        // Broken JSON → 400 before any side effect. The response contract:
        // `message` is the fixed marker, `error` the serde detail.
        let (status, ctype, payload) = handle_download(&state, &empty_headers, b"{not json");
        assert_eq!(status, "400 Bad Request");
        assert!(ctype.contains("json"));
        let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(body["message"], "invalid JSON body");
        // Missing url field → serde error → the same 400.
        let (status, _, payload) = handle_download(&state, &empty_headers, b"{}");
        assert_eq!(status, "400 Bad Request");
        let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(body["message"], "invalid JSON body");
        // Whitespace-only url → 400 "url is required".
        let (status, _, payload) = handle_download(&state, &empty_headers, b"{\"url\": \"   \"}");
        assert_eq!(status, "400 Bad Request");
        let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(body["error"], "empty url");
        // No toast was queued (any success path toasts «Получено от расширения»).
        assert!(state.notify_queue.drain().is_empty());
    }

    // ---------- F2: socket-level contract through the real handle_conn ----------

    /// Binds an ephemeral loopback listener and serves it in a background
    /// thread with the REAL `handle_conn` (the same per-connection plumbing
    /// as production). Ephemeral port – no fixed port and no TEST_LOCK
    /// needed (nothing shared between tests).
    fn spawn_server(state: Arc<AppState>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(s) = stream else { break };
                handle_conn(s, &state);
            }
        });
        port
    }

    /// Writes the request bytes (head + body), optionally half-closes the
    /// write side (EOF for the server's body reader), returns the full
    /// response. A read timeout turns a hang into a panic instead of a
    /// stuck suite.
    fn roundtrip(port: u16, req: &[u8], close_write: bool) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        s.write_all(req).unwrap();
        if close_write {
            s.shutdown(Shutdown::Write).unwrap();
        }
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// A POST /api/download request with the given body; `extra_headers` is
    /// inserted between Content-Length and the blank head separator.
    fn post_download(body: &[u8], extra_headers: &str) -> Vec<u8> {
        let mut req = format!(
            "POST /api/download HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n{extra_headers}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(body);
        req
    }

    #[test]
    fn socket_contract_endpoints_and_origin() {
        let state = test_state();
        let port = spawn_server(Arc::clone(&state));
        // Health endpoint.
        let r = roundtrip(
            port,
            b"GET /api/download/health HTTP/1.1\r\nHost: x\r\n\r\n",
            false,
        );
        assert!(r.starts_with("HTTP/1.1 200 OK"), "health: {r}");
        assert!(r.ends_with("OK"), "health: {r}");
        // CORS preflight – 204 regardless of the Origin (no body flows).
        let r = roundtrip(
            port,
            b"OPTIONS /api/download HTTP/1.1\r\nHost: x\r\nOrigin: chrome-extension://any\r\n\r\n",
            false,
        );
        assert!(r.starts_with("HTTP/1.1 204 No Content"), "OPTIONS: {r}");
        // Unknown endpoint → 404.
        let r = roundtrip(port, b"GET /api/nope HTTP/1.1\r\nHost: x\r\n\r\n", false);
        assert!(r.starts_with("HTTP/1.1 404 Not Found"), "404: {r}");
        // Foreign website origin → 403. The Origin filter runs BEFORE
        // handle_download: the body below is perfectly valid, yet nothing
        // may be queued.
        let body = b"{\"url\": \"https://www.youtube.com/watch?v=x\"}";
        let r = roundtrip(
            port,
            &post_download(body, "Origin: https://evil.example"),
            false,
        );
        assert!(
            r.starts_with("HTTP/1.1 403 Forbidden"),
            "foreign origin: {r}"
        );
        assert!(state.notify_queue.drain().is_empty());
    }

    #[test]
    fn socket_bad_bodies_and_oversize_drop() {
        let state = test_state();
        let port = spawn_server(Arc::clone(&state));
        // Broken JSON body → 400.
        let r = roundtrip(port, &post_download(b"{broken", ""), false);
        assert!(
            r.starts_with("HTTP/1.1 400 Bad Request") && r.contains("invalid JSON body"),
            "broken JSON: {r}"
        );
        // Declared content-length larger than the bytes actually sent + the
        // client half-closes → 400 "truncated body" (EOF for read_body).
        let req = "POST /api/download HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n{\"url\": \"https://x\"}";
        let r = roundtrip(port, req.as_bytes(), true);
        assert!(
            r.starts_with("HTTP/1.1 400 Bad Request") && r.contains("truncated body"),
            "truncated: {r}"
        );
        // Content-length above MAX_BODY → silent drop: the connection
        // closes with NO response bytes at all.
        let req = format!(
            "POST /api/download HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 10
        );
        let r = roundtrip(port, req.as_bytes(), false);
        assert!(r.is_empty(), "oversize must drop silently, got {r:?}");
        // None of the rejected requests queued a toast.
        assert!(state.notify_queue.drain().is_empty());
    }
}
