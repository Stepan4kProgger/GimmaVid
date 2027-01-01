//! Shared mini-HTTP plumbing for the app's two loopback servers.
//!
//! `server` (the extension link server) and `video_server` (the viewer
//! media server) each carried a near-verbatim copy of the same request-head
//! reader, body reader, response formatter and accept loop (~150 duplicated
//! lines; OPTIMIZATION_PLAN area 4). This module is the single copy; each
//! server stays a thin adapter supplying what genuinely differs: head size
//! limits, read chunk sizes, the CORS block (extension server only – the
//! video server must NOT send CORS headers), path routing and log prefixes.
//!
//! The wire behavior of both servers is unchanged by the extraction: status
//! lines, header order, header values and log strings are the contract and
//! are reproduced byte-for-byte (the Russian log/UI strings stay Russian).

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Shutdown-watchdog poll interval. The old accept loops polled a
/// non-blocking listener every 150 ms, which bounded BOTH connection
/// latency and shutdown latency. Now `accept()` blocks (a connection is
/// served the moment it arrives) and this watchdog only bounds how long
/// the server thread takes to notice the stop flag and wake it – 50 ms
/// keeps the stop switch snappy at negligible cost (one sleep per tick).
const WAKE_POLL: Duration = Duration::from_millis(50);
/// Backoff after a failed `accept()` (a real socket error, not a
/// shutdown) – keeps a persistently failing listener from hot-looping.
const ACCEPT_ERROR_SLEEP: Duration = Duration::from_millis(150);

/// Size parameters of the incremental request-head reader.
#[derive(Clone, Copy)]
pub struct HeadOptions {
    pub initial_capacity: usize,
    pub tmp_chunk: usize,
    /// Head size cap in bytes; beyond it the reader gives up
    /// (`HeadOutcome::Oversized`). The extension server uses the body
    /// limit (1 MiB) as before, the video server 8 KiB.
    pub max_head_bytes: usize,
}

/// Result of [`read_head`].
#[derive(Debug)]
pub enum HeadOutcome {
    /// Head terminated by `\r\n\r\n`. `head` excludes the separator;
    /// `rest` are the bytes already received after it (start of the body).
    Complete { head: Vec<u8>, rest: Vec<u8> },
    /// The client closed the connection before completing the head.
    Eof,
    /// The read itself failed (timeout, reset) – the caller logs it.
    Failed(std::io::Error),
    /// The head exceeded `HeadOptions::max_head_bytes`; carries everything
    /// read so far. The payload is PARTIAL (it may end mid-line and
    /// mid-header – it is not a valid head), and the two servers read it
    /// differently (plan item D10): the video server parses it leniently
    /// (a head without a proper request line falls back to
    /// `RequestHead::empty` → its 405/404 answers), the extension server
    /// drops the connection.
    Oversized(Vec<u8>),
}

/// Reads the request head up to the `\r\n\r\n` separator.
///
/// The scan is INCREMENTAL: after each read only the bytes not yet known
/// to be separator-free are re-examined, minus a 3-byte overlap so a
/// `\r\n\r\n` split across two reads is still found. The duplicated
/// original rescanned the whole buffer on every loop iteration – an O(n²)
/// rescan whose cost grew with the buffer (the extension server's cap is
/// 1 MiB, so the quadratic term was real there too).
pub fn read_head<R: Read>(stream: &mut R, opts: HeadOptions) -> HeadOutcome {
    let mut buf: Vec<u8> = Vec::with_capacity(opts.initial_capacity);
    let mut tmp = vec![0u8; opts.tmp_chunk];
    // Index of the first buffer byte not yet known to be separator-free.
    let mut scanned = 0usize;
    loop {
        let start = scanned.saturating_sub(3);
        if let Some(pos) = buf[start..].windows(4).position(|w| w == b"\r\n\r\n") {
            let header_end = start + pos;
            return HeadOutcome::Complete {
                head: buf[..header_end].to_vec(),
                rest: buf[header_end + 4..].to_vec(),
            };
        }
        scanned = buf.len();
        if buf.len() > opts.max_head_bytes {
            return HeadOutcome::Oversized(buf);
        }
        match stream.read(&mut tmp) {
            Ok(0) => return HeadOutcome::Eof,
            Err(e) => return HeadOutcome::Failed(e),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
}

/// Parsed request head: request line + headers (keys lowercased, values
/// trimmed – the extension server's contract).
pub struct RequestHead {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
}

impl RequestHead {
    /// Empty head (no usable request line). The video server's lenient
    /// fallback: empty method/path fall through to its 405/404 answers.
    pub fn empty() -> Self {
        Self {
            method: String::new(),
            path: String::new(),
            headers: HashMap::new(),
        }
    }
}

/// Parses head bytes (everything before `\r\n\r\n`). `None` = the request
/// line lacks the method or the path – the extension server drops such a
/// connection silently, the video server falls back to [`RequestHead::empty`].
pub fn parse_request_head(head: &str) -> Option<RequestHead> {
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
    Some(RequestHead {
        method,
        path,
        headers,
    })
}

/// Reads exactly `content_length` body bytes, starting from `rest` (the
/// bytes already received after the head separator). `None` = the client
/// closed or the read failed before the declared length arrived – the body
/// is TRUNCATED and must not be accepted as complete (the old code broke
/// out of the loop on error/EOF and then `truncate`d the short buffer,
/// silently accepting a partial JSON/cookie payload).
///
/// CALLER CHECKLIST (plan item D10 – this function puts NO size limit of
/// its own):
/// 1. parse `content_length` yourself and reject anything above your cap
///    BEFORE calling – `server.rs` drops the connection when it exceeds
///    `MAX_BODY`; a future caller that forgets this turns read_body into
///    an unbounded read;
/// 2. treat `None` as "truncated" – never accept the partial data.
pub fn read_body<R: Read>(
    stream: &mut R,
    mut rest: Vec<u8>,
    content_length: usize,
    tmp_chunk: usize,
) -> Option<Vec<u8>> {
    let mut tmp = vec![0u8; tmp_chunk];
    while rest.len() < content_length {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return None,
            Ok(n) => rest.extend_from_slice(&tmp[..n]),
        }
    }
    // A single read can overshoot the declared length; keep exactly it.
    rest.truncate(content_length);
    Some(rest)
}

/// Writes a response head. Header ORDER is part of the wire contract of
/// both servers – do not reorder. `cors` adds the extension server's
/// Access-Control-* block (the video server must not send CORS: a foreign
/// website may trigger a request but must not read the bytes cross-origin).
/// `content_range` adds the Content-Range header (video 206/416 only).
/// `extra_headers` (plan item D8) is a verbatim pre-formatted block
/// (CRLF-terminated lines) inserted right after Content-Length – the
/// video server's `/file` head uses it for `Accept-Ranges: bytes`, which
/// replaced its manual head formatter (byte-identical output).
///
/// A `204` status skips Content-Length entirely (RFC 7230 §3.3.2 – a
/// 204 must not carry one, not even `0`; plan item D9). The only 204
/// producer is the extension server's OPTIONS preflight.
pub fn write_response_head<W: Write>(
    stream: &mut W,
    status: &str,
    ctype: &str,
    content_length: u64,
    cors: bool,
    content_range: Option<&str>,
    extra_headers: Option<&str>,
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\n");
    if !status.starts_with("204") {
        head.push_str(&format!("Content-Length: {content_length}\r\n"));
    }
    if let Some(extra) = extra_headers {
        head.push_str(extra);
    }
    if cors {
        head.push_str(
            "Access-Control-Allow-Origin: *\r\n\
             Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
             Access-Control-Allow-Headers: *\r\n\
             Access-Control-Max-Age: 3600\r\n",
        );
    }
    if let Some(cr) = content_range {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())
}

/// Full response with body. Write errors are ignored (the client may be
/// gone; both servers had this contract). `cors` selects the Access-Control
/// block (true for the extension server, false for the video server).
pub fn respond<W: Write>(stream: &mut W, status: &str, ctype: &str, body: &[u8], cors: bool) {
    let _ = write_response_head(stream, status, ctype, body.len() as u64, cors, None, None);
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// Small fixed text/plain notice (the video server's 404/405 answers).
pub fn respond_simple<W: Write>(stream: &mut W, status: &str, body: &[u8]) {
    respond(stream, status, "text/plain; charset=utf-8", body, false);
}

/// Head-only response (no body bytes): HEAD requests and the 416 notice.
pub fn respond_head_only<W: Write>(
    stream: &mut W,
    status: &str,
    ctype: &str,
    len: u64,
    content_range: Option<&str>,
) {
    let _ = write_response_head(stream, status, ctype, len, false, content_range, None);
    let _ = stream.flush();
}

/// Runs the connection accept loop on an ALREADY BOUND listener.
///
/// The listener stays BLOCKING: the old loops polled it non-blocking every
/// 150 ms, adding up to 150 ms of latency to every connection AND to
/// shutdown. When `stop` is Some, a watchdog thread polls the flag every
/// [`WAKE_POLL`] and, once set, self-connects to the listener's own
/// address (classic loopback wake): the connect completes through the
/// listen backlog even if `accept()` is not pending yet, so `accept()`
/// returns a throwaway connection, the loop checks the flag and exits
/// promptly. Shutdown latency is thus bounded by WAKE_POLL (50 ms) instead
/// of 150 ms, and real connections are accepted the moment they arrive.
///
/// `log_prefix` keeps the per-server log strings identical to the
/// pre-refactor ones ("сервер расширений: …" / "видео-сервер: …").
/// `handle` is called per accepted connection – each server spawns its own
/// thread for it (thread-per-connection is intentional, one viewer / one
/// local extension client; do not change it).
pub fn serve_connections(
    listener: &TcpListener,
    stop: Option<Arc<AtomicBool>>,
    log_prefix: &str,
    handle: impl Fn(TcpStream),
) {
    if let Some(stop) = &stop {
        spawn_wake_watchdog(listener, stop, log_prefix);
    }
    loop {
        if stop.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
            break;
        }
        match listener.accept() {
            Ok((stream, _peer)) => {
                // The connection may BE the watchdog's wake-up connect.
                if stop.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
                    break; // the wake connection is dropped here
                }
                handle(stream);
            }
            Err(e) => {
                tracing::warn!("{log_prefix}: accept: {e}");
                if stop.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
                    break;
                }
                std::thread::sleep(ACCEPT_ERROR_SLEEP);
            }
        }
    }
}

/// The shutdown watchdog: sleeps until the stop flag is set, then wakes
/// the blocked `accept()` with a self-connect. Retries a few times – a
/// transient connect failure must not leave the accept thread blocked
/// forever (the backlog holds the connection until `accept()` drains it).
fn spawn_wake_watchdog(listener: &TcpListener, stop: &Arc<AtomicBool>, log_prefix: &str) {
    let Ok(addr) = listener.local_addr() else {
        return;
    };
    let stop = Arc::clone(stop);
    let log_prefix = log_prefix.to_string();
    std::thread::Builder::new()
        .name("http-serve-wake".into())
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(WAKE_POLL);
            }
            for attempt in 0..3 {
                if TcpStream::connect(addr).is_ok() {
                    return;
                }
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(50));
                } else {
                    tracing::warn!("{log_prefix}: не удалось разбудить accept при остановке");
                }
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Reader handing out at most `chunk` bytes per read() call – simulates
    /// short reads (separator split across reads) – and optionally failing
    /// once `fail_after` bytes were served.
    struct ChunkedReader<'a> {
        data: &'a [u8],
        pos: usize,
        chunk: usize,
        fail_after: Option<usize>,
    }

    impl<'a> ChunkedReader<'a> {
        fn new(data: &'a [u8], chunk: usize) -> Self {
            Self {
                data,
                pos: 0,
                chunk,
                fail_after: None,
            }
        }
        fn failing(data: &'a [u8], fail_after: usize) -> Self {
            Self {
                data,
                pos: 0,
                chunk: usize::MAX,
                fail_after: Some(fail_after),
            }
        }
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(limit) = self.fail_after
                && self.pos >= limit
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "reset",
                ));
            }
            let n = self.data[self.pos..].len().min(self.chunk).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    const OPTS: HeadOptions = HeadOptions {
        initial_capacity: 64,
        tmp_chunk: 4,
        max_head_bytes: 1024,
    };
    /// Same caps, but a read chunk bigger than the whole test message – the
    /// head and the body-after-separator arrive in ONE read.
    const OPTS_ONE_READ: HeadOptions = HeadOptions {
        initial_capacity: 64,
        tmp_chunk: 64,
        max_head_bytes: 1024,
    };

    #[test]
    fn read_head_complete_with_body_rest() {
        let data = b"POST /api/download HTTP/1.1\r\nHost: t\r\n\r\nbody-bytes";
        let mut r = ChunkedReader::new(data, 64);
        match read_head(&mut r, OPTS_ONE_READ) {
            HeadOutcome::Complete { head, rest } => {
                assert_eq!(
                    String::from_utf8_lossy(&head),
                    "POST /api/download HTTP/1.1\r\nHost: t"
                );
                assert_eq!(rest, b"body-bytes");
            }
            other => panic!("expected Complete, got {other:?}"),
        }
    }

    /// The separator split across several reads (chunk = 1 byte) must still
    /// be found – this is what the 3-byte scan overlap guarantees.
    #[test]
    fn read_head_separator_split_across_reads() {
        let data = b"GET / HTTP/1.1\r\n\r\n";
        let mut r = ChunkedReader::new(data, 1);
        match read_head(&mut r, OPTS) {
            HeadOutcome::Complete { head, rest } => {
                assert_eq!(head, b"GET / HTTP/1.1");
                assert!(rest.is_empty());
            }
            other => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn read_head_eof_and_error() {
        // No separator, client closes.
        let mut r = ChunkedReader::new(b"GET / HTTP/1.1\r\nHost: t\r\n", 4);
        assert!(matches!(read_head(&mut r, OPTS), HeadOutcome::Eof));
        // Read fails partway.
        let mut r = ChunkedReader::failing(b"GET / HTTP/1.1\r\n", 3);
        assert!(matches!(read_head(&mut r, OPTS), HeadOutcome::Failed(_)));
    }

    #[test]
    fn read_head_oversized() {
        // No separator ever arrives; the reader gives up just past the cap.
        let data = b"x".repeat(2048);
        let mut r = ChunkedReader::new(&data, 100);
        match read_head(&mut r, OPTS) {
            HeadOutcome::Oversized(buf) => {
                assert!(buf.len() > 1024, "gave up too early: {}", buf.len());
                assert!(buf.len() <= 1024 + OPTS.tmp_chunk);
            }
            other => panic!("expected Oversized, got {other:?}"),
        }
    }

    #[test]
    fn parse_request_head_basics() {
        let head =
            "GET /api/x?a=1 HTTP/1.1\r\nHost: t\r\nX-YouTube-Cookies:  a b  \r\nRange: bytes=2-5";
        let h = parse_request_head(head).expect("parse");
        assert_eq!(h.method, "GET");
        assert_eq!(h.path, "/api/x?a=1");
        assert_eq!(h.headers.get("host").map(String::as_str), Some("t"));
        // Keys lowercased, values trimmed (extension-server contract).
        assert_eq!(
            h.headers.get("x-youtube-cookies").map(String::as_str),
            Some("a b")
        );
        assert_eq!(
            h.headers.get("range").map(String::as_str),
            Some("bytes=2-5")
        );
        // No request line / no path -> None (the callers map this).
        assert!(parse_request_head("").is_none());
        assert!(parse_request_head("GET").is_none());
    }

    #[test]
    fn read_body_exact_truncated_and_overshoot() {
        // Exact.
        let mut r = ChunkedReader::new(b"hello", 2);
        assert_eq!(
            read_body(&mut r, vec![], 5, 4).as_deref(),
            Some(&b"hello"[..])
        );
        // Truncated by EOF -> None (the fix: never accept a short body).
        let mut r = ChunkedReader::new(b"hel", 2);
        assert_eq!(read_body(&mut r, vec![], 5, 4), None);
        // Truncated by a read error -> None.
        let mut r = ChunkedReader::failing(b"hel", 3);
        assert_eq!(read_body(&mut r, vec![], 10, 4), None);
        // Overshoot is clamped to the declared length.
        let mut r = ChunkedReader::new(b"helloEXTRA", 10);
        assert_eq!(
            read_body(&mut r, vec![], 5, 4).as_deref(),
            Some(&b"hello"[..])
        );
        // Zero-length body: bytes already in `rest` are dropped.
        let mut r = ChunkedReader::new(b"", 4);
        assert_eq!(
            read_body(&mut r, vec![b'x'], 0, 4).as_deref(),
            Some(&b""[..])
        );
    }

    /// A real connection is accepted and handed to the handler.
    #[test]
    fn serve_connections_handles_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            serve_connections(&listener, None, "тест-сервер", move |_s| {
                let _ = tx.send(());
            });
        });
        let s = TcpStream::connect(addr).expect("connect");
        rx.recv_timeout(Duration::from_secs(5))
            .expect("handler called");
        drop(s);
    }

    /// Shutdown: the accept thread is blocked in `accept()`; setting the
    /// stop flag must wake it via the loopback self-connect and exit the
    /// loop promptly (the old 150 ms poll bounded this; now 50 ms).
    #[test]
    fn serve_connections_stops_promptly_on_flag() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let (tx, rx) = std::sync::mpsc::channel();
        let h = std::thread::spawn(move || {
            serve_connections(
                &listener,
                Some(Arc::clone(&stop_thread)),
                "тест-сервер",
                |_s| {},
            );
            let _ = tx.send(());
        });
        // Let the thread reach the blocking accept() first.
        std::thread::sleep(Duration::from_millis(100));
        stop.store(true, Ordering::SeqCst);
        rx.recv_timeout(Duration::from_secs(3))
            .expect("server thread exited after stop");
        h.join().expect("thread joined");
    }
}
