//! Zero-dependency diagnostic logging facade for the core library.
//!
//! Callers emit privacy-safe, structured `key=value` fields through [`emit`],
//! [`info`], [`warn`], and [`error`]. When no sink is installed, every call
//! returns immediately without allocating or evaluating the formatting closure.

use std::sync::{Arc, OnceLock};

/// Receiving callback for formatted diagnostic events `(level, target, fields)`.
pub type Sink = Arc<dyn Fn(&'static str, &'static str, &str) + Send + Sync>;

static SINK: OnceLock<Sink> = OnceLock::new();

/// Install the process-wide diagnostic sink once.
///
/// Returns `true` if this call installed the sink, or `false` if one was
/// already registered.
pub fn install(sink: Sink) -> bool {
    SINK.set(sink).is_ok()
}

/// Return `true` when a diagnostic sink has been installed.
#[inline]
pub fn enabled() -> bool {
    SINK.get().is_some()
}

/// Emit a diagnostic event only if a sink is installed.
#[inline]
pub fn emit(level: &'static str, target: &'static str, write: impl FnOnce(&mut String)) {
    let Some(sink) = SINK.get() else {
        return;
    };
    let mut fields = String::with_capacity(128);
    write(&mut fields);
    sink(level, target, &fields);
}

/// Emit an `INFO` diagnostic event.
#[inline]
pub fn info(target: &'static str, write: impl FnOnce(&mut String)) {
    emit("INFO", target, write);
}

/// Emit a `WARN` diagnostic event.
#[inline]
pub fn warn(target: &'static str, write: impl FnOnce(&mut String)) {
    emit("WARN", target, write);
}

/// Emit an `ERROR` diagnostic event.
#[inline]
pub fn error(target: &'static str, write: impl FnOnce(&mut String)) {
    emit("ERROR", target, write);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn disabled_or_enabled_emit_executes_cleanly() {
        let calls = AtomicUsize::new(0);
        emit("INFO", "diag_test", |buf| {
            calls.fetch_add(1, Ordering::Relaxed);
            buf.push_str("event=probe");
        });
        assert_eq!(calls.load(Ordering::Relaxed), usize::from(enabled()));
    }
}
