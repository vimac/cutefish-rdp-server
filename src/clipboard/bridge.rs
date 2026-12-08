//! Domain bridge between the CLIPRDR backend (Tokio/RDP side) and the
//! data-control client (its own Wayland thread).
//!
//! Commands go RDP -> Wayland; events go Wayland -> RDP. Every request carries
//! a oneshot reply and a deadline, so a stalled clipboard owner can never hang
//! an RDP session or the local event loop.

use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot};

use super::{DataRequest, DataResponse, Selection};

/// How long the RDP side waits for the local clipboard to answer a request.
/// Cutefish's clipboard service settles in ~50 ms; five seconds is generous
/// while still bounding a hung owner.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Commands sent from the RDP backend to the Wayland clipboard worker.
#[derive(Debug)]
pub enum Command {
    /// Stop the worker thread explicitly (used on shutdown).
    Stop,
    /// Read the current local selection (its MIME list), without data.
    Current {
        reply: oneshot::Sender<Option<Selection>>,
    },
    /// Read bytes for one MIME of the current selection.
    Read {
        request: DataRequest,
        reply: oneshot::Sender<Option<DataResponse>>,
    },
    /// Publish a selection received from the RDP client.
    Publish {
        selection: Selection,
        reply: oneshot::Sender<bool>,
    },
}

/// Events sent from the Wayland worker to the RDP backend.
#[derive(Debug, Clone)]
pub enum Event {
    /// The local clipboard changed; the RDP side should advertise it.
    LocalCopy(Selection),
    /// The local clipboard was cleared.
    Cleared,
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

    async fn call<T>(&self, build: impl FnOnce(oneshot::Sender<T>) -> Command) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        if self.commands.send(build(tx)).is_err() {
            return None; // worker is gone
        }
        match tokio::time::timeout(REPLY_TIMEOUT, rx).await {
            Ok(Ok(value)) => Some(value),
            Ok(Err(_)) => None, // worker dropped the reply
            Err(_) => None,     // deadline
        }
    }

    pub async fn current(&self) -> Option<Selection> {
        self.call(|reply| Command::Current { reply })
            .await
            .flatten()
    }

    pub async fn read(&self, mime_type: impl Into<String>) -> Option<DataResponse> {
        self.call(|reply| Command::Read {
            request: DataRequest {
                mime_type: mime_type.into(),
            },
            reply,
        })
        .await
        .flatten()
    }

    pub async fn publish(&self, selection: Selection) -> bool {
        self.call(|reply| Command::Publish { selection, reply })
            .await
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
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
                        let _ = reply.send(Some(Selection::text("hi")));
                    }
                    Command::Read { reply, .. } => {
                        let _ = reply.send(Some(DataResponse {
                            data: b"hi".to_vec(),
                        }));
                    }
                    Command::Publish { reply, .. } => {
                        let _ = reply.send(true);
                    }
                }
            }
        });
        assert_eq!(
            client.current().await.unwrap().kind,
            super::super::SelectionKind::Text("hi".into())
        );
        assert_eq!(client.read("text/plain").await.unwrap().data, b"hi");
        assert!(client.publish(Selection::text("x")).await);
        drop(client);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn client_returns_none_when_worker_is_gone() {
        let (tx, rx) = mpsc::unbounded_channel::<Command>();
        let (event_tx, _event_rx) = broadcast::channel(16);
        let client = Client::new(tx, event_tx);
        drop(rx); // worker gone
        assert!(client.read("text/plain").await.is_none());
        assert!(client.current().await.is_none());
        assert!(!client.publish(Selection::text("x")).await);
    }
}
