//! CLIPRDR backend and factory: bridges IronRDP's clipboard channel to the
//! local clipboard worker through owned domain values.

mod backend;
mod download;
mod factory;
mod incoming;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use ironrdp_server::ServerEvent;
use tokio::sync::mpsc;

use crate::error::{Error, Result};

pub use factory::ClipboardFactory;

/// The RDP server's event queue, installed once per server by `RdpServer`.
pub(super) type EventSender = Arc<OnceLock<mpsc::UnboundedSender<ServerEvent>>>;

/// Where files the RDP client copies are downloaded.
///
/// The directory lives under the XDG runtime dir, which is tmpfs: downloads
/// occupy RAM while they exist and vanish with the session instead of
/// outliving it on disk. That is why their total size is bounded.
#[derive(Debug)]
pub struct DownloadStore {
    root: PathBuf,
    root_text: String,
    next_id: AtomicU64,
}

impl DownloadStore {
    pub fn new(runtime_dir: &Path) -> Result<Self> {
        let root = runtime_dir
            .join("cutefish-rdp-server")
            .join("clipboard-files");
        let root_text = root
            .to_str()
            .map(str::to_string)
            .ok_or_else(|| Error::Clipboard {
                operation: "locate the clipboard download directory",
                reason: format!("{} is not valid UTF-8", root.display()),
            })?;
        Ok(Self {
            root,
            root_text,
            next_id: AtomicU64::new(0),
        })
    }

    /// The download directory as the IronRDP core wants to know it.
    pub fn path(&self) -> &str {
        &self.root_text
    }

    /// Remove what earlier runs left behind. Blocking; meant for startup.
    pub fn sweep(&self) {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                tracing::warn!(path = %self.root.display(), error = %err, "cannot list leftover clipboard downloads");
                return;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if let Err(err) = std::fs::remove_dir_all(&path) {
                tracing::warn!(path = %path.display(), error = %err, "cannot remove a leftover clipboard download");
            }
        }
    }

    /// A not yet existing directory for one downloaded file selection.
    fn new_dir(&self) -> PathBuf {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.root.join(format!("recv-{id}"))
    }

    /// Remove `dir` once `grace` has passed: a local file manager may still be
    /// pasting from it.
    fn remove_after(&self, dir: PathBuf, grace: Duration) {
        // Outside the runtime, which only happens at shutdown, nothing pastes
        // from the directory any more.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        runtime.spawn(async move {
            tokio::time::sleep(grace).await;
            match tokio::fs::remove_dir_all(&dir).await {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    tracing::warn!(path = %dir.display(), error = %err, "cannot remove a replaced clipboard download");
                }
                _ => {}
            }
        });
    }
}
