//! RDP layer: IronRDP acceptor + display updates + input translation.
//!
//! This layer never touches Wayland. It exchanges domain types with the
//! capture/input threads over channels.

mod clipboard;
mod display;
mod gfx;
mod input;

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

use self::clipboard::ClipboardFactory;
pub use self::clipboard::DownloadStore;
use self::gfx::{EventSender, GfxFactory};
use self::input::InputHandler;
use crate::clipboard::bridge::Client;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::frame::FrameSlot;
use crate::wayland::input::InputEvent;
use display::Display;

/// Build a not-yet-running RDP server. The caller owns the server, takes its
/// [`RdpServer::handle`] and awaits `run()`; the tray start/stop depends on
/// this separation. `downloads` is where files the client copies are fetched to.
pub fn build(
    config: &Config,
    size: DesktopSize,
    pointer: RGBAPointer,
    input_tx: UnboundedSender<InputEvent>,
    frames: Arc<FrameSlot>,
    clipboard: Client,
    downloads: Arc<DownloadStore>,
) -> Result<RdpServer> {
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
        .with_cliprdr_factory(Some(Box::new(ClipboardFactory::new(
            clipboard,
            downloads,
            config.clipboard_max_bytes,
        ))))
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
    let (variants, validator) = credentials_setup(config)?;
    server.set_credential_list(variants);
    server.set_credential_validator(Some(validator));
    Ok(server)
}

pub fn desktop_size(width: u16, height: u16) -> DesktopSize {
    DesktopSize { width, height }
}

fn ensure_identity(config: &Config) -> Result<(PathBuf, PathBuf)> {
    let cert = config.cert.clone();
    let key = cert.with_file_name("key.pem");
    match (cert.exists(), key.exists()) {
        (true, true) => return Ok((cert, key)),
        (false, false) => {}
        _ => {
            return Err(Error::RdpConfig {
                reason: format!(
                    "only one of {} and {} exists; remove one to regenerate both",
                    cert.display(),
                    key.display()
                ),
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
    let directory = cert.parent().ok_or_else(|| Error::RdpConfig {
        reason: format!("{} has no parent directory", cert.display()),
    })?;
    std::fs::create_dir_all(directory).map_err(|err| Error::System {
        operation: "create the TLS certificate directory",
        detail: format!("{}: {err}", directory.display()),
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

/// Validates against the encrypted credentials file. The file is read for
/// every connection, so edits apply without a restart; a failure to read it
/// is a backend error, not a rejection.
struct CredentialsFileCheck {
    path: PathBuf,
}

#[async_trait]
impl CredentialValidator for CredentialsFileCheck {
    async fn validate(
        &self,
        credentials: &Credentials,
    ) -> std::result::Result<CredentialDecision, CredentialValidationError> {
        tracing::info!(
            username = %credentials.username,
            domain = ?credentials.domain,
            "RDP credential received"
        );
        let file =
            crate::credentials::read(&self.path, &crate::credentials::key_path(&self.path, None))
                .map_err(CredentialValidationError::new)?;
        let decision =
            if crate::credentials::verify(&file, &credentials.username, &credentials.password) {
                CredentialDecision::Accept
            } else {
                tracing::warn!(username = %credentials.username, "RDP credential rejected");
                CredentialDecision::Reject
            };
        Ok(decision)
    }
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
/// local hostname so that the bare-username match covers these common
/// spellings. CredSSP only checks the first entry, so the first user comes
/// first.
fn credential_variants(entries: &[crate::credentials::Entry]) -> Vec<Credentials> {
    let hostname = std::fs::read_to_string("/etc/hostname")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let mut domains = vec![None, Some("localhost".to_string())];
    if !hostname.is_empty() {
        domains.push(Some(hostname.clone()));
        domains.push(Some(format!("{hostname}.local")));
    }

    let mut variants = Vec::new();
    for entry in entries {
        for domain in &domains {
            variants.push(Credentials {
                username: entry.username.clone(),
                password: entry.password.clone(),
                domain: domain.clone(),
            });
        }
        for domain in &domains {
            let Some(domain) = domain else { continue };
            variants.push(Credentials {
                username: format!("{domain}\\{}", entry.username),
                password: entry.password.clone(),
                domain: None,
            });
            variants.push(Credentials {
                username: format!("{}@{domain}", entry.username),
                password: entry.password.clone(),
                domain: None,
            });
        }
    }
    variants
}

/// The credentials to accept: the encrypted file when set, the single
/// `USER`/`PASSWORD` pair otherwise.
fn credentials_setup(config: &Config) -> Result<(Vec<Credentials>, Arc<dyn CredentialValidator>)> {
    if let Some(path) = config.credentials.as_ref() {
        let entries = crate::credentials::read(path, &crate::credentials::key_path(path, None))?;
        if let Err(err) = crate::credentials::warn_if_writable(path) {
            tracing::warn!(error = %err, "the credentials file should be readable only by its owner");
        }
        let variants = credential_variants(&entries);
        let validator = CredentialsFileCheck { path: path.clone() };
        return Ok((variants, Arc::new(validator)));
    }
    let variants = credential_variants(&[crate::credentials::Entry {
        username: config.username.clone(),
        password: config.password.clone(),
    }]);
    let validator = CredentialCheck {
        username: config.username.clone(),
        password: config.password.clone(),
    };
    Ok((variants, Arc::new(validator)))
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
