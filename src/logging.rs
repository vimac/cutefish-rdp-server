//! Logging is initialized exactly once, from the binary entry point.

use tracing::level_filters::LevelFilter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::EnvFilter;

use crate::error::{Error, Result};

/// Show what the code logs in the output of a failing test. Exactly one test
/// in a binary may call it before any logging happens.
#[cfg(test)]
pub(crate) fn test_logs() {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_max_level(tracing::Level::DEBUG)
        .without_time()
        .with_target(false)
        .try_init();
}

pub fn init() -> Result<()> {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .with_env_var("CUTEFISH_RDP_LOG")
        .from_env_lossy();

    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().compact())
        .with(filter)
        .try_init()
        .map_err(|err| Error::Logging {
            reason: err.to_string(),
        })
}
