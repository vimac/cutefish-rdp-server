//! Local clipboard via wlr-data-control-v1.
//!
//! Runs on its own OS thread with its own `wl_display`: Wayland proxies are
//! not `Send`, and the capture worker must keep its tight 60 fps loop. The
//! thread receives commands from the RDP side and publishes selection events
//! back, exchanging only owned domain values (never wl objects).

mod selection;
mod worker;

use std::thread::JoinHandle;

use tokio::sync::mpsc;

use crate::clipboard::bridge::{Client, Command, Event};
use crate::error::Error;
use crate::error::Result;
use crate::wayland::Session;

/// Handle to the clipboard worker thread. Dropping it stops the worker.
pub struct ClipboardWorker {
    commands: mpsc::UnboundedSender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl ClipboardWorker {
    /// Connect a fresh Wayland display as a clipboard client and start the
    /// event loop. Fails explicitly if the data-control global is not
    /// available (the executable is not on the compositor's clipboard
    /// allowlist).
    pub fn start(session: &Session) -> Result<(Self, mpsc::UnboundedReceiver<Event>, Client)> {
        let (command_tx, command_rx) = mpsc::unbounded_channel::<Command>();
        let (event_tx, event_rx) = mpsc::unbounded_channel::<Event>();

        let session = session.clone();
        let thread = std::thread::Builder::new()
            .name("clipboard".to_string())
            .spawn(move || match worker::run(session, command_rx, event_tx) {
                Ok(()) => tracing::info!("clipboard worker stopped"),
                Err(err) => tracing::error!(error = %err, "clipboard worker exited"),
            })
            .map_err(|err| Error::Clipboard {
                operation: "spawn the clipboard worker thread",
                reason: err.to_string(),
            })?;

        Ok((
            Self {
                commands: command_tx.clone(),
                thread: Some(thread),
            },
            event_rx,
            Client::new(command_tx.clone()),
        ))
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
