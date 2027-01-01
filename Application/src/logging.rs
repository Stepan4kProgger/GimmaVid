//! In-memory application log: the tail of the latest lines for the "Log"
//! tab in "Advanced settings" (diagnostics for the developer/support).
//!
//! Runs alongside the fmt output: the `MemoryLayer` layer intercepts tracing
//! events and stores them in a ring buffer with timestamps.

use std::{collections::VecDeque, sync::OnceLock};

use parking_lot::Mutex;
use tracing::{Event, Subscriber, field::Visit};
use tracing_subscriber::layer::{Context, Layer};

const CAP: usize = 500;

static LOG: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();

fn buf() -> &'static Mutex<VecDeque<String>> {
    LOG.get_or_init(|| Mutex::new(VecDeque::with_capacity(CAP)))
}

/// Append a line to the log (with a timestamp).
pub fn note(msg: impl AsRef<str>) {
    push_line(msg.as_ref());
}

fn push_line(msg: &str) {
    // Plan item B19: the date is part of the timestamp – a session that
    // crosses midnight used to produce ambiguous lines in the log.
    let ts = chrono::Local::now().format("%m-%d %H:%M:%S");
    let mut q = buf().lock();
    if q.len() >= CAP {
        q.pop_front();
    }
    q.push_back(format!("[{ts}] {msg}"));
}

/// Log tail (oldest first) for display/copying.
pub fn tail() -> Vec<String> {
    buf().lock().iter().cloned().collect()
}

/// Tracing layer: formats an event into a short line and puts it in the buffer.
#[derive(Clone, Copy, Default)]
pub struct MemoryLayer;

impl<S: Subscriber> Layer<S> for MemoryLayer {
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        // The level filter (EnvFilter) is applied to the layer in main.rs, but
        // we additionally hard-ignore the chatty graphics backend: wgpu/naga
        // spam TRACE events on every frame and mouse movement – they are not
        // needed in the application log at any logging level.
        let _ = ctx;
        let target_full = event.metadata().target();
        if target_full.starts_with("wgpu") || target_full.starts_with("naga") {
            return;
        }
        let mut v = MsgVisitor::default();
        event.record(&mut v);
        let meta = event.metadata();
        let level = match *meta.level() {
            tracing::Level::ERROR => "ERROR",
            tracing::Level::WARN => "WARN",
            tracing::Level::INFO => "INFO",
            tracing::Level::DEBUG => "DEBUG",
            tracing::Level::TRACE => "TRACE",
        };
        let target = meta.target();
        let target = target.rsplit(':').next().unwrap_or(target);
        push_line(&format!("[{level}] {target}: {}", v.finish()));
    }
}

/// Collects the `message` field (the format string with substituted values);
/// the remaining fields are appended comma-separated – rare, but useful.
#[derive(Default)]
struct MsgVisitor {
    msg: String,
    extra: Vec<String>,
}

impl MsgVisitor {
    fn finish(self) -> String {
        if self.extra.is_empty() {
            self.msg
        } else {
            format!("{} ({})", self.msg, self.extra.join(", "))
        }
    }
}

impl Visit for MsgVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.msg = format!("{value:?}").trim_matches('"').to_string();
        } else {
            self.extra.push(format!("{}={:?}", field.name(), value));
        }
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.msg = value.to_string();
        } else {
            self.extra.push(format!("{}={value:?}", field.name()));
        }
    }
}
