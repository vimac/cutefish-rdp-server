//! Local clipboard via wlr-data-control-v1.
//!
//! Runs on its own OS thread with its own `wl_display`: Wayland proxies are
//! not `Send`, and the capture worker must keep its tight frame loop. The
//! thread receives commands from the RDP side and publishes selection events
//! back, exchanging only owned domain values (never wl objects).

mod selection;
mod transfer;
mod worker;

use std::thread::JoinHandle;

use tokio::sync::mpsc;

use crate::clipboard::bridge::{Client, Command};
use crate::error::{Error, Result};
use crate::wayland::Session;

/// Events buffered per RDP session; a session that falls behind re-reads the
/// clipboard instead of replaying a stale backlog.
const EVENT_CAPACITY: usize = 16;

/// Handle to the clipboard worker thread. Dropping it stops the worker.
pub struct ClipboardWorker {
    commands: mpsc::UnboundedSender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl ClipboardWorker {
    /// Connect a fresh Wayland display as a clipboard client and start the
    /// event loop. Fails explicitly if the data-control global is not
    /// available (the executable is not on the compositor's clipboard
    /// allowlist). `max_bytes` caps what a local clipboard owner may hand
    /// over: the configured clipboard maximum.
    pub fn start(session: &Session, max_bytes: u64) -> Result<(Self, Client)> {
        let (command_tx, command_rx) = mpsc::unbounded_channel::<Command>();
        let (event_tx, _event_rx) = tokio::sync::broadcast::channel(EVENT_CAPACITY);

        let session = session.clone();
        let thread = std::thread::Builder::new()
            .name("clipboard".to_string())
            .spawn({
                let event_tx = event_tx.clone();
                move || match worker::run(session, command_rx, event_tx, max_bytes as usize) {
                    Ok(()) => tracing::info!("clipboard worker stopped"),
                    Err(err) => tracing::error!(
                        error = %err,
                        "clipboard worker exited; the clipboard will not sync until the service is restarted"
                    ),
                }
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
            Client::new(command_tx, event_tx),
        ))
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        // A worker that already exited just ignores this; its loop never blocks on a pipe.
        let _ = self.commands.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::Content;
    use std::time::Duration;

    /// The whole worker against a real compositor: publish remote content,
    /// have wl-paste take it, watch a wl-copy come back as a local copy, and
    /// see our own echo suppressed. Needs sway or a compositing WM plus
    /// wl-clipboard, as run by scripts/smoke-clipboard.sh:
    /// `cargo test -- --ignored clipboard_worker_round_trips_through_the_compositor`
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs a running compositor and wl-clipboard on WAYLAND_DISPLAY"]
    async fn clipboard_worker_round_trips_through_the_compositor() {
        crate::logging::test_logs();
        tracing::info!("smoke: starting");
        let session = Session::from_environment().expect("WAYLAND_DISPLAY/XDG_RUNTIME_DIR set");
        let (_worker, client) =
            ClipboardWorker::start(&session, crate::config::DEFAULT_CLIPBOARD_MAX_BYTES)
                .expect("data-control available");

        // Publish remote content; the compositor echoes it as the selection.
        let content = Content::RichText {
            text: Some("rdp-smoke 远端内容".into()),
            html: None,
        };
        client
            .publish(content)
            .await
            .expect("the publish is accepted");
        tracing::info!("smoke: published");

        // A paste from outside really takes the published bytes. wl-paste
        // adds a newline of its own unless told not to.
        let pasted = std::process::Command::new("wl-paste")
            .arg("--no-newline")
            .output()
            .expect("wl-paste runs")
            .stdout;
        tracing::info!(bytes = ?pasted, "smoke: wl-paste returned");
        assert_eq!(pasted, "rdp-smoke 远端内容".as_bytes());

        // The echo makes the worker track the selection; wait for it.
        tokio::time::timeout(Duration::from_secs(5), async {
            while client.current().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("our own selection never became visible to the worker");
        tracing::info!("smoke: echo visible in the tracker");
        // Reading it serves the bytes through our own source: the compositor
        // asks the worker for the content it just published.
        let read = client
            .read(crate::clipboard::mime::TEXT_UTF8)
            .await
            .expect("our own selection is readable");
        assert_eq!(read.data, "rdp-smoke 远端内容".as_bytes());
        assert_eq!(read.mime_type, crate::clipboard::mime::TEXT_UTF8);

        // Our own echo must not look like a local copy: no event within 300 ms.
        let mut events = client.subscribe();
        tokio::time::timeout(Duration::from_millis(300), events.recv())
            .await
            .expect_err("the echo of our own publish was taken for a local copy");
        tracing::info!("smoke: echo suppressed");

        // A local copy reaches the worker as a selection change, and its
        // bytes are readable. wl-copy forks a child that keeps serving the
        // selection; with stdio pipes left open such a child would block
        // `output()` forever, so nothing is inherited.
        let status = std::process::Command::new("wl-copy")
            .arg("本地复制")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("wl-copy runs")
            .wait()
            .expect("wl-copy exits");
        assert!(status.success());
        tracing::info!("smoke: wl-copy done");
        // Replacing our source first announces its loss (Replaced), then the
        // new selection (LocalCopy); the local copy is the second event.
        let mut formats = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.expect("the event channel is alive");
                tracing::info!(?event, "smoke: event after the local copy");
                if let crate::clipboard::bridge::Event::LocalCopy(offered) = event {
                    formats = offered;
                    break;
                }
            }
        })
        .await
        .expect("the local copy was not seen in time");
        assert!(
            formats
                .iter()
                .any(|mime| mime == crate::clipboard::mime::TEXT_UTF8),
            "the text copy offers no UTF-8 text: {formats:?}"
        );
        let read = client
            .read(crate::clipboard::mime::TEXT_UTF8)
            .await
            .expect("the local copy is readable");
        assert_eq!(read.data, "本地复制".as_bytes());
        tracing::info!("smoke: round trip complete");
    }
}
