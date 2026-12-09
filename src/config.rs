//! Configuration must be fully validated before startup; default values must
//! never mask missing security-critical settings.

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;

use crate::error::{Error, Result};

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub allow_lan: bool,
    pub cert_dir: PathBuf,
    pub username: String,
    pub password: String,
    pub max_fps: u8,
    /// Monitor to capture, by wl_output name or 1-based index; `None` takes
    /// the first one.
    pub output: Option<String>,
    /// Largest clipboard payload accepted, in either direction: one format
    /// read or data response, one downloaded file, and a whole downloaded or
    /// advertised file selection are each held to this size. Big payloads
    /// would crowd out the display update stream they share the RDP
    /// connection with, which is why the default is small.
    pub clipboard_max_bytes: u64,
}

/// Largest clipboard payload accepted by default.
pub const DEFAULT_CLIPBOARD_MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Largest value accepted for the setting. The protocol itself carries 64-bit
/// sizes and offsets; only one range request counts bytes in u32, and this
/// server splits transfers into 4 MiB chunks anyway. The bound only catches a
/// mistyped value: downloads land in tmpfs and formats the RDP side cannot
/// split travel as one message, so what fits RAM and one chunk is what works.
pub const MAX_CLIPBOARD_MAX_BYTES: u64 = 1024 * 1024 * 1024 * 1024;

/// Below this, the clipboard could not carry even a small screenshot.
pub const MIN_CLIPBOARD_MAX_BYTES: u64 = 1024 * 1024;

impl Config {
    /// Probe mode needs no RDP credentials; they are only required to listen.
    pub fn for_probe() -> Self {
        Self {
            listen: "127.0.0.1:3389"
                .parse()
                .expect("hardcoded loopback address is valid"),
            allow_lan: false,
            cert_dir: PathBuf::from("/tmp/cutefish-rdp-server"),
            username: String::new(),
            password: String::new(),
            max_fps: 10,
            output: None,
            clipboard_max_bytes: DEFAULT_CLIPBOARD_MAX_BYTES,
        }
    }

    pub fn from_environment() -> Result<Self> {
        let mut config = Self::for_probe();
        if let Some(value) = env::var_os("CUTEFISH_RDP_LISTEN") {
            config.listen = value
                .to_string_lossy()
                .parse()
                .map_err(|_| Error::InvalidConfig {
                    reason: "CUTEFISH_RDP_LISTEN must be a socket address like 127.0.0.1:3389"
                        .into(),
                })?;
        }
        config.allow_lan = env::var_os("CUTEFISH_RDP_ALLOW_LAN").is_some_and(|v| v == "1");
        if let Some(value) = env::var_os("CUTEFISH_RDP_CERT_DIR") {
            config.cert_dir = PathBuf::from(value);
        }
        config.username = env::var("CUTEFISH_RDP_USER").map_err(|_| Error::RdpConfig {
            reason: "CUTEFISH_RDP_USER must be set",
        })?;
        config.password = env::var("CUTEFISH_RDP_PASSWORD").map_err(|_| Error::RdpConfig {
            reason: "CUTEFISH_RDP_PASSWORD must be set",
        })?;
        if let Some(value) = env::var_os("CUTEFISH_RDP_MAX_FPS") {
            config.max_fps = value
                .to_string_lossy()
                .parse()
                .map_err(|_| Error::InvalidConfig {
                    reason: "CUTEFISH_RDP_MAX_FPS must be a number between 1 and 60".into(),
                })?;
        }
        config.output = env::var_os("CUTEFISH_RDP_OUTPUT")
            .map(|value| value.to_string_lossy().trim().to_string())
            .filter(|value| !value.is_empty());
        if let Some(value) = env::var_os("CUTEFISH_RDP_CLIPBOARD_MAX") {
            let parsed = value.to_string_lossy().trim().parse::<u64>().map_err(|_| {
                Error::InvalidConfig {
                    reason: "CUTEFISH_RDP_CLIPBOARD_MAX must be a number of bytes".into(),
                }
            })?;
            if !(MIN_CLIPBOARD_MAX_BYTES..=MAX_CLIPBOARD_MAX_BYTES).contains(&parsed) {
                return Err(Error::InvalidConfig {
                    reason: format!(
                        "CUTEFISH_RDP_CLIPBOARD_MAX must be between {} and {} bytes; the default is {}",
                        MIN_CLIPBOARD_MAX_BYTES,
                        MAX_CLIPBOARD_MAX_BYTES,
                        DEFAULT_CLIPBOARD_MAX_BYTES
                    ),
                });
            }
            config.clipboard_max_bytes = parsed;
        }
        config.validate_listener()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if !self.allow_lan && !self.listen.ip().is_loopback() {
            return Err(Error::InvalidConfig {
                reason:
                    "non-loopback listen address requires CUTEFISH_RDP_ALLOW_LAN=1 and a password"
                        .into(),
            });
        }
        Ok(())
    }

    fn validate_listener(&self) -> Result<()> {
        self.validate()?;
        if self.username.is_empty() || self.password.is_empty() {
            return Err(Error::RdpConfig {
                reason: "CUTEFISH_RDP_USER and CUTEFISH_RDP_PASSWORD must both be set",
            });
        }
        if !(1..=60).contains(&self.max_fps) {
            return Err(Error::InvalidConfig {
                reason: "CUTEFISH_RDP_MAX_FPS must be between 1 and 60".into(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_config_is_valid() {
        Config::for_probe()
            .validate()
            .expect("loopback config is valid");
    }

    #[test]
    fn lan_listen_requires_explicit_opt_in() {
        let mut config = Config::for_probe();
        config.listen = "0.0.0.0:3389".parse().expect("valid address");
        assert!(matches!(
            config.validate(),
            Err(Error::InvalidConfig { .. })
        ));
    }

    #[test]
    fn listener_requires_credentials() {
        let config = Config::for_probe();
        assert!(matches!(
            config.validate_listener(),
            Err(Error::RdpConfig { .. })
        ));
    }

    #[test]
    fn clipboard_max_defaults_to_twenty_mib() {
        assert_eq!(Config::for_probe().clipboard_max_bytes, 20 * 1024 * 1024);
    }
}
