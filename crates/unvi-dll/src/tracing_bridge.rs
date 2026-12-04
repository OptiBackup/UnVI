//! Forwards `tracing` warnings and errors from the ported subsystems (XMem,
//! DirectStorage, XG, AcpHal) to the UnVI diagnostics log.

use std::fmt::{Debug, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};
use unvi_diagnostics::{Severity, record};

struct Bridge {
    next_span: AtomicU64,
    level: Level,
}

#[derive(Default)]
struct Fields(String);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        let _ = if field.name() == "message" {
            write!(self.0, "{value:?}")
        } else {
            write!(self.0, "{}={value:?}", field.name())
        };
    }
}

impl Subscriber for Bridge {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= self.level
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_span.fetch_add(1, Ordering::Relaxed))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let metadata = event.metadata();
        let severity = match *metadata.level() {
            Level::ERROR => Severity::Error,
            Level::WARN => Severity::Warning,
            Level::INFO => Severity::Info,
            _ => Severity::Trace,
        };
        record(severity, metadata.target(), fields.0);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// Installs the bridge once; a subscriber set elsewhere is kept.
/// `UNVI_TRACING=info|debug` widens it beyond warnings and errors.
pub(crate) fn install() {
    let level = match std::env::var("UNVI_TRACING").as_deref() {
        Ok("info") => Level::INFO,
        Ok("debug") => Level::DEBUG,
        _ => Level::WARN,
    };
    let bridge = Bridge {
        next_span: AtomicU64::new(1),
        level,
    };
    if tracing::subscriber::set_global_default(bridge).is_err() {
        record(
            Severity::Warning,
            "tracing",
            "a tracing subscriber was already installed",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warnings_reach_diagnostics() {
        let bridge = Bridge {
            next_span: AtomicU64::new(1),
            level: Level::WARN,
        };
        tracing::subscriber::with_default(bridge, || {
            tracing::warn!(area = "dstorage", "bridge probe {}", 7);
            tracing::info!("filtered out");
        });
        let events = unvi_diagnostics::snapshot();
        assert!(events.iter().any(|event| {
            event.severity == Severity::Warning
                && event.message.contains("bridge probe 7")
                && event.message.contains("area=\"dstorage\"")
        }));
        assert!(
            !events
                .iter()
                .any(|event| event.message.contains("filtered out"))
        );
    }
}
