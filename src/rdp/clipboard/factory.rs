//! CliprdrBackendFactory + ServerEventSender for the RDP server builder.
//!
//! One factory is shared by all connections of one server; each connection
//! gets its own backend instance (as required by IronRDP), all sharing the
//! local clipboard Client, the server event queue, and the download directory.

use std::sync::{Arc, OnceLock};

use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc;

use crate::clipboard::bridge::Client;

use super::backend::ClipboardBackend;
use super::{DownloadStore, EventSender};

#[derive(Debug)]
pub struct ClipboardFactory {
    events: EventSender,
    client: Client,
    downloads: Arc<DownloadStore>,
    max_bytes: u64,
}

impl ClipboardFactory {
    /// `max_bytes` is the configured clipboard maximum, in bytes.
    pub fn new(client: Client, downloads: Arc<DownloadStore>, max_bytes: u64) -> Self {
        Self {
            events: Arc::new(OnceLock::new()),
            client,
            downloads,
            max_bytes,
        }
    }
}

impl CliprdrBackendFactory for ClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(ClipboardBackend::new(
            Arc::clone(&self.events),
            self.client.clone(),
            Arc::clone(&self.downloads),
            self.max_bytes,
        ))
    }
}

impl ServerEventSender for ClipboardFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        if self.events.set(sender).is_err() {
            tracing::warn!(
                "the RDP server installed its event queue twice; the first one stays in use"
            );
        }
    }
}

impl CliprdrServerFactory for ClipboardFactory {}
