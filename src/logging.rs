//! Where the log goes, and how much of it there is.

use cipherstream::core::traits::DomainResult;
use std::path::Path;
use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{
    EnvFilter, Layer,
    fmt::{self, writer::BoxMakeWriter},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

/// Log a node to files in `log_dir`, and unless there is something else in the
/// terminal, to standard output.
///
/// Returns a WorkerGuard that must be kept alive for logs to be written
pub fn init_for_node(log_dir: &Path, quiet: bool, console: bool) -> DomainResult<WorkerGuard> {
    const FILE_PREFIX: &str = "cipherstream_node";

    // File rotation policy
    let roll_env = std::env::var("CIPHERSTREAM_LOG_ROLL").unwrap_or_else(|_| "daily".to_string());
    let file_appender = RollingFileAppender::builder()
        .rotation(match roll_env.as_str() {
            "hourly" => Rotation::HOURLY,
            _ => Rotation::DAILY,
        })
        .filename_prefix(FILE_PREFIX)
        .build(log_dir)
        .map_err(|e| format!("Failed to log to {}: {e}", log_dir.display()))?;
    let (non_blocking_appender, guard) = tracing_appender::non_blocking(file_appender);

    // File format (text or json)
    let file_json = std::env::var("CIPHERSTREAM_LOG_FILE_FORMAT")
        .ok()
        .as_deref()
        == Some("json");
    let file_layer = if file_json {
        fmt::layer()
            .json()
            .with_writer(non_blocking_appender)
            .with_ansi(false)
            .boxed()
    } else {
        fmt::layer()
            .with_writer(non_blocking_appender)
            .with_ansi(false)
            .boxed()
    };

    tracing_subscriber::registry()
        .with(log_filter(quiet, "info"))
        .with(console.then(|| console_layer(BoxMakeWriter::new(std::io::stdout))))
        .with(file_layer)
        .init();

    Ok(guard)
}

/// Log a command to standard error, so that its output can be used by scripts
pub fn init_for_command(quiet: bool) {
    let console_layer =
        console_layer(BoxMakeWriter::new(std::io::stderr)).with_filter(log_filter(quiet, "warn"));
    tracing_subscriber::registry().with(console_layer).init();
}

fn console_layer<S>(writer: BoxMakeWriter) -> Box<dyn Layer<S> + Send + Sync>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    let console_json = std::env::var("CIPHERSTREAM_LOG_FORMAT").ok().as_deref() == Some("json");
    if console_json {
        fmt::layer().json().with_writer(writer).boxed()
    } else {
        fmt::layer().with_writer(writer).boxed()
    }
}

/// Determine log level with priority:
/// 1) quiet flag -> force warnings
/// 2) CIPHERSTREAM_LOG_LEVEL env var
/// 3) RUST_LOG env var
/// 4) the given default
fn log_filter(quiet: bool, default: &str) -> EnvFilter {
    if quiet {
        EnvFilter::new("warn,libp2p_swarm=warn")
    } else if let Ok(level) = std::env::var("CIPHERSTREAM_LOG_LEVEL") {
        EnvFilter::new(format!("{level},libp2p_swarm=warn"))
    } else {
        EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(format!("{default},libp2p_swarm=warn")))
    }
}
