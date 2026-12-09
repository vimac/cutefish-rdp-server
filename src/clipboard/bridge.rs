//! Domain bridge between the CLIPRDR backend (Tokio/RDP side) and the
//! data-control client (its own Wayland thread).
//!
//! Commands go RDP -> Wayland; events go Wayland -> RDP. Every command carries
//! a oneshot reply and a deadline, so a stalled clipboard owner can never hang
//! an RDP session or the local event loop. A command answers with the unified
//! [`Error`], which says whether the worker is gone, hung, or rejected the
//! request and why.

use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot};

use super::{Content, ReadData};
use crate::error::{Error, Result};

/// How long the RDP side waits for the local clipboard to answer a command.
/// Cutefish's clipboard service settles in ~50 ms; five seconds is generous
/// while still bounding a hung owner. The worker's own pipe deadlines are
/// shorter, so it can still report the reason before the RDP side gives up.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Commands sent from the RDP backend to the Wayland clipboard worker.
#[derive(Debug)]
pub enum Command {
    /// Stop the worker thread explicitly (used on shutdown).
    Stop,
    /// List the MIME types the local clipboard offers, without reading data.
    /// An empty list means the clipboard is empty.
    Current {
        reply: oneshot::Sender<Result<Vec<String>>>,
    },
    /// Read one MIME type of the current local selection.
    Read {
        mime_type: String,
        reply: oneshot::Sender<Result<ReadData>>,
    },
    /// Make `content` the local clipboard selection.
    Publish {
        content: Content,
        reply: oneshot::Sender<Result<()>>,
    },
}

/// Events sent from the Wayland worker to the RDP backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The local clipboard selection changed; carries the offered MIME types.
    LocalCopy(Vec<String>),
    /// The local clipboard was cleared.
    Cleared,
    /// The selection this server published was replaced, so the local
    /// clipboard no longer holds remote content.
    Replaced,
}

/// Client handle used by the RDP backend. Clonable; all methods are bounded.
#[derive(Debug, Clone)]
pub struct Client {
    commands: mpsc::UnboundedSender<Command>,
    events: broadcast::Sender<Event>,
}

impl Client {
    pub fn new(commands: mpsc::UnboundedSender<Command>, events: broadcast::Sender<Event>) -> Self {
        Self { commands, events }
    }

    /// Subscribe to local clipboard changes. Each RDP session subscribes
    /// separately so it can re-advertise when the local selection changes.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    async fn call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
    ) -> Result<T> {
        self.call_within(REPLY_TIMEOUT, build).await
    }

    async fn call_within<T>(
        &self,
        timeout: Duration,
        build: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.commands.send(build(tx)).map_err(|_| worker_gone())?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            // The worker dropped the reply without answering: it is shutting down.
            Ok(Err(_)) => Err(worker_gone()),
            Err(_) => Err(Error::Clipboard {
                operation: "await the local clipboard worker",
                reason: format!("no answer within {timeout:?}; the clipboard owner may be hung"),
            }),
        }
    }

    /// The MIME types the local clipboard currently offers.
    pub async fn current(&self) -> Result<Vec<String>> {
        self.call(|reply| Command::Current { reply }).await
    }

    /// Read one MIME type of the current local selection.
    pub async fn read(&self, mime_type: impl Into<String>) -> Result<ReadData> {
        let mime_type = mime_type.into();
        self.call(|reply| Command::Read { mime_type, reply }).await
    }

    /// Make `content` the local clipboard selection.
    pub async fn publish(&self, content: Content) -> Result<()> {
        self.call(|reply| Command::Publish { content, reply }).await
    }
}

fn worker_gone() -> Error {
    Error::Clipboard {
        operation: "reach the local clipboard worker",
        reason: "the clipboard worker is not running; restart the service".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::mime;
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn client_reads_from_worker() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Command>();
        let (event_tx, _event_rx) = broadcast::channel(16);
        let client = Client::new(tx, event_tx);
        let worker = tokio::spawn(async move {
            while let Some(command) = rx.recv().await {
                match command {
                    Command::Stop => break,
                    Command::Current { reply } => {
                        let _ = reply.send(Ok(mime::text_mimes()));
                    }
                    Command::Read { mime_type, reply } => {
                        let _ = reply.send(Ok(ReadData {
                            mime_type,
                            data: b"hi".to_vec(),
                        }));
                    }
                    Command::Publish { reply, .. } => {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        });
        assert_eq!(client.current().await.unwrap(), mime::text_mimes());
        let read = client.read(mime::TEXT_UTF8).await.unwrap();
        assert_eq!(read.mime_type, mime::TEXT_UTF8);
        assert_eq!(read.data, b"hi");
        client
            .publish(Content::Image { png: vec![1] })
            .await
            .unwrap();
        drop(client);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn client_reports_a_gone_worker() {
        let (tx, rx) = mpsc::unbounded_channel::<Command>();
        let (event_tx, _event_rx) = broadcast::channel(16);
        let client = Client::new(tx, event_tx);
        drop(rx); // worker gone
        for message in [
            client.read(mime::TEXT_PLAIN).await.unwrap_err(),
            client.current().await.unwrap_err(),
            client
                .publish(Content::Image { png: Vec::new() })
                .await
                .unwrap_err(),
        ] {
            assert!(message.to_string().contains("not running"), "{message}");
        }
    }

    #[tokio::test]
    async fn client_reports_a_hung_worker_with_the_timeout() {
        let (tx, _rx) = mpsc::unbounded_channel::<Command>();
        let (event_tx, _event_rx) = broadcast::channel(16);
        let client = Client::new(tx, event_tx);
        let error = client
            .call_within(Duration::ZERO, |reply| Command::Read {
                mime_type: mime::TEXT_PLAIN.to_string(),
                reply,
            })
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("no answer within"), "{message}");
        assert!(message.contains("hung"), "{message}");
    }

    #[tokio::test]
    async fn the_worker_can_state_why_a_read_is_rejected() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Command>();
        let (event_tx, _event_rx) = broadcast::channel(16);
        let client = Client::new(tx, event_tx);
        tokio::spawn(async move {
            while let Some(command) = rx.recv().await {
                if let Command::Read { reply, .. } = command {
                    let _ = reply.send(Err(Error::Clipboard {
                        operation: "read local clipboard data",
                        reason: "the current selection does not offer image/png".into(),
                    }));
                }
            }
        });
        let error = client.read(mime::PNG).await.unwrap_err();
        assert!(
            error.to_string().contains("does not offer image/png"),
            "{error}"
        );
    }
}
