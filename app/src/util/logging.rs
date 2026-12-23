use std::{io::IsTerminal, path::Path};

use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{InitError, RollingFileAppender, Rotation},
};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

const MAX_LOG_FILES: usize = 14;

pub struct LogGuards {
    _file: WorkerGuard,
}

fn default_directive() -> &'static str {
    if cfg!(debug_assertions) {
        "synche=debug,swarm_discovery=error,warn"
    } else {
        "synche=info,swarm_discovery=error,warn"
    }
}

pub fn init(log_dir: &Path) -> Result<LogGuards, InitError> {
    let file_appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("synche.log")
        .max_log_files(MAX_LOG_FILES)
        .build(log_dir)?;
    let (file_writer, file_guard) = tracing_appender::non_blocking(file_appender);

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_directive()));

    let stdout_layer = fmt::layer()
        .with_target(false)
        .with_ansi(std::io::stdout().is_terminal());

    let file_layer = fmt::layer()
        .with_writer(file_writer)
        .with_ansi(false)
        .with_target(true);

    tracing_subscriber::registry()
        .with(env_filter)
        .with(stdout_layer)
        .with(file_layer)
        .init();

    Ok(LogGuards { _file: file_guard })
}
