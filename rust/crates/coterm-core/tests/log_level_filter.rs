//! The global logger must keep dependency TRACE/DEBUG records off the terminal
//! hot path. alacritty_terminal logs one `log::trace!` per parsed escape
//! sequence; in the Windows release build those records were formatted,
//! redacted and written to a console for every byte of TUI output.
//!
//! This test binary installs the production subscriber (registry +
//! GlobalLogger, which also installs the `log` bridge), so it must stay in its
//! own file: the global dispatcher can be set only once per process.

use std::{
    fmt,
    sync::atomic::{AtomicUsize, Ordering},
};

use coterm_core::GlobalLogger;
use tracing::Level;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

static FORMATTED: AtomicUsize = AtomicUsize::new(0);

/// Counts how often a log argument is actually formatted.
struct CountingArg;

impl fmt::Display for CountingArg {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        FORMATTED.fetch_add(1, Ordering::SeqCst);
        formatter.write_str("formatted")
    }
}

#[test]
fn dependency_trace_and_debug_records_are_rejected_before_formatting() {
    tracing_subscriber::registry()
        .with(GlobalLogger)
        .try_init()
        .expect("install the production subscriber once in this test binary");

    // `log` bridge: the global max level is capped, so the macro bails out
    // before evaluating its arguments.
    assert!(log::max_level() <= log::LevelFilter::Debug);
    assert!(!log::log_enabled!(target: "alacritty_terminal::ansi", log::Level::Trace));
    assert!(!log::log_enabled!(target: "alacritty_terminal::ansi", log::Level::Debug));
    assert!(log::log_enabled!(target: "alacritty_terminal::ansi", log::Level::Warn));
    for _ in 0..1_000 {
        log::trace!(target: "alacritty_terminal::ansi", "[unhandled] {}", CountingArg);
        log::debug!(target: "alacritty_terminal::ansi", "Carriage return {}", CountingArg);
    }
    assert_eq!(FORMATTED.load(Ordering::SeqCst), 0);

    // Native tracing records: third-party crates are capped at INFO, Coterm's
    // own crates at DEBUG, and nothing reaches TRACE.
    assert!(!tracing::enabled!(target: "alacritty_terminal::term", Level::TRACE));
    assert!(!tracing::enabled!(target: "wry::webview", Level::DEBUG));
    assert!(!tracing::enabled!(target: "portable_pty::cmdbuilder", Level::DEBUG));
    assert!(tracing::enabled!(target: "wry::webview", Level::INFO));
    assert!(tracing::enabled!(target: "coterm_terminal::manager", Level::DEBUG));
    assert!(!tracing::enabled!(target: "coterm_terminal::manager", Level::TRACE));
    for _ in 0..1_000 {
        tracing::trace!(target: "alacritty_terminal::term", value = %CountingArg, "Linefeed");
    }
    assert_eq!(FORMATTED.load(Ordering::SeqCst), 0);
}
