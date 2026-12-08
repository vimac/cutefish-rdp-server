//! CLIPRDR backend and factory: bridges IronRDP's clipboard channel to the
//! local clipboard worker through owned domain values.

mod backend;
mod download;
mod factory;

pub use factory::ClipboardFactory;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use ironrdp_cliprdr::pdu::{FileContentsResponse, FileDescriptor};
use ironrdp_server::ServerEvent;
use tokio::sync::mpsc;

use crate::clipboard::bridge::Client;

/// Private directory for files downloaded from the RDP client. Uses the XDG
/// runtime dir so it disappears on reboot and never lands in home storage.
pub fn download_dir() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    runtime.join("cutefish-rdp-server").join("clipboard-files")
}

/// Forward an incoming FileContentsResponse to the download state machine.
pub fn handle_file_contents_response(response: &FileContentsResponse<'_>) {
    download::on_response(response);
}

/// Start downloading the file list an RDP client just copied.
pub fn start_incoming_download(
    events: Arc<OnceLock<mpsc::UnboundedSender<ServerEvent>>>,
    files: &[FileDescriptor],
    clip_data_id: Option<u32>,
    client: Client,
) {
    download::start(events, files, clip_data_id, client);
}

/// Remove stale download directories left by previous sessions.
#[allow(dead_code)]
pub fn cleanup_downloads() {
    let dir = download_dir();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}
