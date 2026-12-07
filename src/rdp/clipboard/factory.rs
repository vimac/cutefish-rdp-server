//! CliprdrBackendFactory + ServerEventSender for the RDP server builder.
//!
//! One factory is shared by all connections; each connection gets its own
//! backend instance (as required by IronRDP), all sharing the local clipboard
//! Client and the server event channel.

use std::sync::{Arc, OnceLock};

use ironrdp_cliprdr::backend::{CliprdrBackend, CliprdrBackendFactory};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc;

use crate::clipboard::bridge::Client;

use super::backend::ClipboardBackend;

#[derive(Debug)]
pub struct ClipboardFactory {
    events: Arc<OnceLock<mpsc::UnboundedSender<ServerEvent>>>,
    client: Client,
}

impl ClipboardFactory {
    pub fn new(client: Client) -> Self {
        Self {
            events: Arc::new(OnceLock::new()),
            client,
        }
    }
}

impl CliprdrBackendFactory for ClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(ClipboardBackend::new(
            Arc::clone(&self.events),
            self.client.clone(),
        ))
    }
}

impl ServerEventSender for ClipboardFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        let _ = self.events.set(sender);
    }
}

impl CliprdrServerFactory for ClipboardFactory {}
