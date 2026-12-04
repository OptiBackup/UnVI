#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const EVENT_CAPACITY: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Trace,
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
pub struct DiagnosticEvent {
    pub sequence: u64,
    pub timestamp_ms: u128,
    pub severity: Severity,
    pub subsystem: String,
    pub message: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub imports_resolved: u64,
    pub imports_pending: u64,
    pub hooks_installed: u64,
    pub graphics_calls: u64,
    pub shader_bytes_seen: u64,
}

#[derive(Default)]
pub struct Metrics {
    imports_resolved: AtomicU64,
    imports_pending: AtomicU64,
    hooks_installed: AtomicU64,
    graphics_calls: AtomicU64,
    shader_bytes_seen: AtomicU64,
}

impl Metrics {
    pub fn resolved_import(&self) {
        self.imports_resolved.fetch_add(1, Ordering::Relaxed);
    }

    pub fn pending_import(&self) {
        self.imports_pending.fetch_add(1, Ordering::Relaxed);
    }

    pub fn installed_hook(&self) {
        self.hooks_installed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn graphics_call(&self) {
        self.graphics_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub fn shader_bytes(&self, bytes: usize) {
        self.shader_bytes_seen
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            imports_resolved: self.imports_resolved.load(Ordering::Relaxed),
            imports_pending: self.imports_pending.load(Ordering::Relaxed),
            hooks_installed: self.hooks_installed.load(Ordering::Relaxed),
            graphics_calls: self.graphics_calls.load(Ordering::Relaxed),
            shader_bytes_seen: self.shader_bytes_seen.load(Ordering::Relaxed),
        }
    }
}

fn events() -> &'static Mutex<VecDeque<DiagnosticEvent>> {
    static EVENTS: OnceLock<Mutex<VecDeque<DiagnosticEvent>>> = OnceLock::new();
    EVENTS.get_or_init(|| Mutex::new(VecDeque::with_capacity(EVENT_CAPACITY)))
}

pub fn metrics() -> &'static Metrics {
    static METRICS: Metrics = Metrics {
        imports_resolved: AtomicU64::new(0),
        imports_pending: AtomicU64::new(0),
        hooks_installed: AtomicU64::new(0),
        graphics_calls: AtomicU64::new(0),
        shader_bytes_seen: AtomicU64::new(0),
    };
    &METRICS
}

/// Ends the process after recording where: an abort leaves no other trace.
#[track_caller]
pub fn abort() -> ! {
    let at = std::panic::Location::caller();
    record(
        Severity::Error,
        "abort",
        format!("unrecoverable state at {}:{}", at.file(), at.line()),
    );
    std::process::abort();
}

pub fn record(severity: Severity, subsystem: impl Into<String>, message: impl Into<String>) {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    let subsystem = subsystem.into();
    let message = message.into();
    if let Some(log) = log_file() {
        // One write per line, formatted outside the lock: `writeln!` on a bare File issues a
        // write per fragment, which serialized the title's job threads behind this mutex.
        let line = format!("{timestamp_ms} {severity:?} [{subsystem}] {message}\n");
        let mut log = log.lock().unwrap_or_else(|error| error.into_inner());
        // Written per line so the log survives a crash of the host process.
        let _ = log.write_all(line.as_bytes());
    }
    let mut events = events().lock().unwrap_or_else(|error| error.into_inner());
    let sequence = events
        .back()
        .map_or(1, |event| event.sequence.wrapping_add(1));
    if events.len() == EVENT_CAPACITY {
        events.pop_front();
    }
    events.push_back(DiagnosticEvent {
        sequence,
        timestamp_ms,
        severity,
        subsystem,
        message,
    });
}

/// Optional mirror of every event, enabled by setting `UNVI_LOG` to a file path.
fn log_file() -> Option<&'static Mutex<File>> {
    static LOG: OnceLock<Option<Mutex<File>>> = OnceLock::new();
    LOG.get_or_init(|| {
        let path = std::env::var_os("UNVI_LOG")?;
        File::create(path).ok().map(Mutex::new)
    })
    .as_ref()
}

pub fn snapshot() -> Vec<DiagnosticEvent> {
    events()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver, SyncSender};

    #[test]
    fn metrics_are_monotonic() {
        let metrics = Metrics::default();
        metrics.resolved_import();
        metrics.pending_import();
        metrics.graphics_call();
        assert_eq!(metrics.snapshot().imports_resolved, 1);
        assert_eq!(metrics.snapshot().imports_pending, 1);
        assert_eq!(metrics.snapshot().graphics_calls, 1);
    }

    #[test]
    fn global_event_buffer_is_bounded_and_orders_concurrent_writes() {
        struct DelayedMessage(SyncSender<()>, Receiver<()>);

        impl From<DelayedMessage> for String {
            fn from(DelayedMessage(started, finish): DelayedMessage) -> Self {
                started.send(()).unwrap();
                finish.recv().unwrap();
                "delayed".into()
            }
        }

        for index in 0..(EVENT_CAPACITY + 8) {
            record(Severity::Trace, "test", index.to_string());
        }
        let (started, wait_started) = mpsc::sync_channel(0);
        let (finish, wait_finish) = mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                record(
                    Severity::Trace,
                    "test",
                    DelayedMessage(started, wait_finish),
                )
            });
            wait_started.recv().unwrap();
            record(Severity::Trace, "test", "immediate");
            finish.send(()).unwrap();
        });

        let events = snapshot();
        assert_eq!(events.len(), EVENT_CAPACITY);
        assert_eq!(events[EVENT_CAPACITY - 2].message, "immediate");
        assert_eq!(events[EVENT_CAPACITY - 1].message, "delayed");
        assert!(
            events
                .windows(2)
                .all(|pair| pair[0].sequence < pair[1].sequence)
        );
    }
}
