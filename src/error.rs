//! Unified error type: every error states who failed, doing what, why, and
//! how to fix it.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "required environment variable {name} is missing or empty; \
         start the service from the Cutefish user session or set {name}={hint}"
    )]
    MissingEnvironment {
        name: &'static str,
        hint: &'static str,
    },

    #[error(
        "Wayland display {display} is unavailable at {runtime}; \
         confirm cutefish-compositor is running and WAYLAND_DISPLAY is correct"
    )]
    DisplayUnavailable { display: String, runtime: PathBuf },

    #[error(
        "required Wayland global {global} is missing on {display}; \
         check the compositor version and the trusted executable allowlist"
    )]
    MissingGlobal {
        global: &'static str,
        display: String,
    },

    #[error("Wayland protocol failure in {component}: {detail}")]
    Protocol {
        component: &'static str,
        detail: String,
    },

    #[error("system call {operation} failed: {detail}")]
    System {
        operation: &'static str,
        detail: String,
    },

    #[error("screen capture failed: {reason}")]
    Capture { reason: String },

    #[error("computer control was not granted: {reason}")]
    Control { reason: String },

    #[error("invalid configuration: {reason}")]
    InvalidConfig { reason: &'static str },

    #[error("RDP configuration error: {reason}")]
    RdpConfig { reason: &'static str },

    #[error("TLS certificate setup failed: {detail}")]
    Tls { detail: String },

    #[error("tracing subscriber could not be installed: {reason}")]
    Logging { reason: String },

    #[error("clipboard {operation} failed: {reason}")]
    Clipboard {
        operation: &'static str,
        reason: String,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_environment_error_tells_user_how_to_fix_it() {
        let message = Error::MissingEnvironment {
            name: "WAYLAND_DISPLAY",
            hint: "cutefish-0",
        }
        .to_string();
        assert!(message.contains("WAYLAND_DISPLAY"));
        assert!(message.contains("cutefish-0"));
    }

    #[test]
    fn missing_global_error_points_at_the_allowlist() {
        let message = Error::MissingGlobal {
            global: "cutefish_computer_control_manager_v1",
            display: "cutefish-0".into(),
        }
        .to_string();
        assert!(message.contains("trusted executable allowlist"));
    }

    #[test]
    fn capture_error_keeps_compositor_reason() {
        let message = Error::Capture {
            reason: "the submitted buffer does not match the session constraints".into(),
        }
        .to_string();
        assert!(message.contains("buffer does not match"));
    }
}
