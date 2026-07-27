//! Structured logging setup (SPEC.md sections 13.1 and 13.2).
//!
//! Symphony writes `key=value` structured records to stderr, and optionally mirrors them to a file
//! sink. Issue-related records carry `issue_id` and `issue_identifier`; coding-agent session
//! records additionally carry `session_id`.

use std::io::IsTerminal;
use std::path::Path;
use std::sync::Mutex;

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};

/// Environment variable controlling log verbosity, using `tracing` filter syntax.
pub const FILTER_ENV: &str = "SYMPHONY_LOG";

/// What actually got wired up, so the caller can report degraded sinks to the operator.
#[derive(Debug, Clone, Default)]
pub struct LoggingStatus {
    /// Path of the attached file sink, when one was requested and opened.
    pub file_sink: Option<String>,
    /// Why the requested file sink could not be attached.
    pub file_sink_error: Option<String>,
}

/// Install the global subscriber.
///
/// A file sink that cannot be opened is reported and skipped rather than being fatal: losing a log
/// sink must not take the orchestrator down (SPEC.md section 13.2).
pub fn init(log_file: Option<&Path>) -> LoggingStatus {
    let filter = EnvFilter::try_from_env(FILTER_ENV)
        .or_else(|_| EnvFilter::try_new("info"))
        .unwrap_or_default();

    let stderr_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_ansi(std::io::stderr().is_terminal());

    let mut status = LoggingStatus::default();

    let file = log_file.and_then(|path| {
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            Ok(file) => {
                status.file_sink = Some(path.display().to_string());
                Some(file)
            }
            Err(e) => {
                status.file_sink_error =
                    Some(format!("could not open log sink {}: {e}", path.display()));
                None
            }
        }
    });

    let registry = tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer);

    // `try_init` keeps repeated setup (for example across integration tests) from panicking.
    let result = match file {
        Some(file) => registry
            .with(
                fmt::layer()
                    .with_writer(Mutex::new(file))
                    .with_target(false)
                    .with_ansi(false),
            )
            .try_init(),
        None => registry.try_init(),
    };

    if result.is_ok() {
        if let Some(error) = &status.file_sink_error {
            tracing::warn!(outcome = "degraded", reason = %error, "log sink unavailable");
        }
    }

    status
}
