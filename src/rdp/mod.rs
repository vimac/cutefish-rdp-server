//! RDP layer: IronRDP acceptor + display updates + input translation.
//!
//! This layer never touches Wayland. It exchanges domain types with the
//! capture/input threads over channels.

mod display;
mod gfx;
mod input;
mod source;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ironrdp::pdu::rdp::capability_sets::{BitmapCodecs, Codec, CodecProperty, NsCodec};
use ironrdp::server::{
    CredentialDecision, CredentialValidationError, CredentialValidator, Credentials, DesktopSize,
    RGBAPointer, RdpServer, TlsIdentityCtx,
};
use tokio::sync::mpsc::UnboundedSender;

use self::gfx::{EventSender, GfxFactory};
use self::input::InputHandler;
use self::source::ApprovalSource;
use crate::config::Config;
use crate::confirm::ConfirmGate;
use crate::error::{Error, Result};
use crate::frame::FrameSlot;
use crate::wayland::input::InputEvent;
use display::Display;

/// Build a not-yet-running RDP server and the TCP source that gates every
/// incoming connection on local approval before any protocol bytes are read.
/// The caller owns both, takes the server's handle, and awaits `serve(&mut source)`.
pub async fn build(
    config: &Config,
    size: DesktopSize,
    pointer: RGBAPointer,
    input_tx: UnboundedSender<InputEvent>,
    frames: Arc<FrameSlot>,
    gate: Arc<ConfirmGate>,
) -> Result<(RdpServer, ApprovalSource)> {
    let source = ApprovalSource::bind(config.listen, Arc::clone(&gate))
        .await
        .map_err(|err| Error::System {
            operation: "bind the RDP listener",
            detail: err.to_string(),
        })?;
    let (cert, key) = ensure_identity(config)?;
    let identity = TlsIdentityCtx::init_from_paths(&cert, &key).map_err(|err| Error::Tls {
        detail: err.to_string(),
    })?;
    let acceptor = identity.make_acceptor().map_err(|err| Error::Tls {
        detail: err.to_string(),
    })?;

    let gfx_sender: EventSender = Arc::new(Mutex::new(None));
    let display = Display {
        size,
        pointer,
        frames: Arc::clone(&frames),
        gfx_sender: Arc::clone(&gfx_sender),
        pump: Arc::new(Mutex::new(None)),
    };
    let mut server = RdpServer::builder()
        .with_addr(config.listen)
        .with_hybrid(acceptor, identity.pub_key)
        .with_input_handler(InputHandler { tx: input_tx })
        .with_display_handler(display)
        .with_gfx_factory(Some(Box::new(GfxFactory { sender: gfx_sender })))
        // Windows App requires the server to advertise NSCodec; offering only
        // RemoteFX/QOI fails PopulateCacCodecCaps and renders a black screen.
        // Frames are sent as plain bitmap updates.
        .with_bitmap_codecs(BitmapCodecs(vec![Codec {
            id: 1,
            property: CodecProperty::NsCodec(NsCodec {
                is_dynamic_fidelity_allowed: true,
                is_subsampling_allowed: true,
                color_loss_level: 3,
            }),
        }]))
        .build();
    let variants = credential_variants(&config.username, &config.password);
    server.set_credential_list(variants);
    server.set_credential_validator(Some(Arc::new(CredentialCheck {
        username: config.username.clone(),
        password: config.password.clone(),
    })));
    Ok((server, source))
}

pub fn desktop_size(width: u16, height: u16) -> DesktopSize {
    DesktopSize { width, height }
}

fn ensure_identity(config: &Config) -> Result<(PathBuf, PathBuf)> {
    let cert = config.cert_dir.join("cert.pem");
    let key = config.cert_dir.join("key.pem");
    match (cert.exists(), key.exists()) {
        (true, true) => return Ok((cert, key)),
        (false, false) => {}
        _ => {
            return Err(Error::RdpConfig {
                reason:
                    "only one of cert.pem and key.pem exists; remove the directory to regenerate",
            });
        }
    }

    let hostname = std::fs::read_to_string("/etc/hostname")
        .map_err(|err| Error::System {
            operation: "read system hostname for TLS certificate",
            detail: err.to_string(),
        })?
        .trim()
        .to_string();
    let names = vec![
        "localhost".to_string(),
        format!("{hostname}.local"),
        hostname,
    ];
    let certified = rcgen::generate_simple_self_signed(names).map_err(|err| Error::Tls {
        detail: err.to_string(),
    })?;
    std::fs::create_dir_all(&config.cert_dir).map_err(|err| Error::System {
        operation: "create TLS certificate directory",
        detail: err.to_string(),
    })?;
    std::fs::write(&cert, certified.cert.pem()).map_err(|err| Error::System {
        operation: "write TLS certificate",
        detail: err.to_string(),
    })?;
    std::fs::write(&key, certified.key_pair.serialize_pem()).map_err(|err| Error::System {
        operation: "write TLS private key",
        detail: err.to_string(),
    })?;
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).map_err(|err| {
        Error::System {
            operation: "restrict TLS private key permissions",
            detail: err.to_string(),
        }
    })?;
    tracing::warn!(cert = %cert.display(), "generated a self-signed TLS certificate");
    Ok((cert, key))
}

struct CredentialCheck {
    username: String,
    password: String,
}

#[async_trait]
impl CredentialValidator for CredentialCheck {
    async fn validate(
        &self,
        credentials: &Credentials,
    ) -> std::result::Result<CredentialDecision, CredentialValidationError> {
        tracing::info!(
            username = %credentials.username,
            domain = ?credentials.domain,
            "RDP credential received"
        );
        let bare = self.username.as_str();
        let accepted_name = credentials.username == bare
            || credentials.username.ends_with(&format!("\\{bare}"))
            || credentials.username.starts_with(&format!("{bare}@"));
        let decision = if accepted_name && credentials.password == self.password {
            CredentialDecision::Accept
        } else {
            tracing::warn!(username = %credentials.username, "RDP credential rejected");
            CredentialDecision::Reject
        };
        Ok(decision)
    }
}

/// RDP clients often send the username with a host or domain prefix
/// (`DOMAIN\user`, `user@host`). Seed a set of variants derived from the
/// local hostname so that [`CredentialCheck`]'s bare-username match covers
/// these common spellings.
fn credential_variants(username: &str, password: &str) -> Vec<Credentials> {
    let hostname = std::fs::read_to_string("/etc/hostname")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let mut domains = vec![None, Some("localhost".to_string())];
    if !hostname.is_empty() {
        domains.push(Some(hostname.clone()));
        domains.push(Some(format!("{hostname}.local")));
    }

    let mut variants = Vec::new();
    for domain in &domains {
        variants.push(Credentials {
            username: username.to_string(),
            password: password.to_string(),
            domain: domain.clone(),
        });
    }
    for domain in &domains {
        let Some(domain) = domain else { continue };
        variants.push(Credentials {
            username: format!("{domain}\\{username}"),
            password: password.to_string(),
            domain: None,
        });
        variants.push(Credentials {
            username: format!("{username}@{domain}"),
            password: password.to_string(),
            domain: None,
        });
    }
    variants
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_size_is_forwarded() {
        let size = desktop_size(1920, 1080);
        assert_eq!(size.width, 1920);
        assert_eq!(size.height, 1080);
    }
}
