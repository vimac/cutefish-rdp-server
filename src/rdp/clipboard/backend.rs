//! CliprdrBackend implementation backed by the local clipboard Client.
//!
//! P0: text and image in both directions. Files are handled by the core
//! library's state machine but the OS-side file adapter lands in a later
//! phase; file formats are deliberately not advertised yet.

use std::sync::{Arc, OnceLock};

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
    FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId,
    OwnedFormatDataResponse,
};
use ironrdp_core::impl_as_any;
use ironrdp_server::ServerEvent;
use tokio::sync::mpsc;

use crate::clipboard::adapter;
use crate::clipboard::bridge::Client;
use crate::clipboard::{mime, Selection, SelectionKind};

type EventSender = Arc<OnceLock<mpsc::UnboundedSender<ServerEvent>>>;

/// Per-connection backend. All callbacks that need to talk to the local
/// clipboard spawn a short task; the shared event sender is captured by clone.
#[derive(Debug)]
pub struct ClipboardBackend {
    events: EventSender,
    client: Client,
    /// Formats the RDP client last advertised (remote copy).
    remote_formats: Vec<ClipboardFormat>,
}

impl_as_any!(ClipboardBackend);

impl ClipboardBackend {
    pub fn new(events: EventSender, client: Client) -> Self {
        Self {
            events,
            client,
            remote_formats: Vec::new(),
        }
    }

    fn queue(&self, message: ClipboardMessage) {
        if let Some(tx) = self.events.get() {
            if let Err(err) = tx.send(ServerEvent::Clipboard(message)) {
                tracing::warn!(error = %err, "cannot queue a clipboard message");
            }
        }
    }

    /// Advertise the current local selection to the RDP client.
    fn advertise_local(&self) {
        let events = Arc::clone(&self.events);
        let client = self.client.clone();
        tokio::spawn(async move {
            match client.current().await {
                Some(selection) if !selection.is_empty() => {
                    let formats = mime::rdp_formats_for(&selection.formats);
                    tracing::info!(count = formats.len(), "advertising local clipboard formats");
                    if let Some(tx) = events.get() {
                        let _ = tx.send(ServerEvent::Clipboard(
                            ClipboardMessage::SendInitiateCopy(formats),
                        ));
                    }
                }
                _ => tracing::debug!("local clipboard is empty; nothing to advertise"),
            }
        });
    }

    /// Re-advertise whenever the local clipboard changes. Without this the
    /// client never learns about a new local copy until it tries a paste of
    /// formats from an old advertisement.
    fn watch_local_changes(&self) {
        let events = Arc::clone(&self.events);
        let mut rx = self.client.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(crate::clipboard::bridge::Event::LocalCopy(selection)) => {
                        let formats = mime::rdp_formats_for(&selection.formats);
                        if formats.is_empty() {
                            continue; // file-only selections need the file phase
                        }
                        tracing::info!(
                            count = formats.len(),
                            "local clipboard changed; re-advertising"
                        );
                        if let Some(tx) = events.get() {
                            let _ = tx.send(ServerEvent::Clipboard(
                                ClipboardMessage::SendInitiateCopy(formats),
                            ));
                        }
                    }
                    Ok(crate::clipboard::bridge::Event::Cleared) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

impl CliprdrBackend for ClipboardBackend {
    fn temporary_directory(&self) -> &str {
        "" // no file transfers in P0
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // No file clipboard, no locking: text and bitmap only.
        ClipboardGeneralCapabilityFlags::empty()
    }

    fn on_ready(&mut self) {
        tracing::info!("CLIPRDR channel ready; advertising local clipboard");
        self.advertise_local();
        self.watch_local_changes();
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.remote_formats = available_formats.to_vec();
        let names: Vec<String> = available_formats
            .iter()
            .map(|f| {
                f.name
                    .as_ref()
                    .map(|n| n.value().to_string())
                    .unwrap_or_else(|| format!("CF_{}", f.id.value()))
            })
            .collect();
        tracing::debug!(formats = ?names, "remote clipboard formats changed");
        // Pull the client's content so the local clipboard mirrors it. Prefer
        // text, then bitmap; the core library handles the request/response.
        let preferred = [
            ClipboardFormatId::CF_UNICODETEXT,
            ClipboardFormatId::CF_DIBV5,
            ClipboardFormatId::CF_DIB,
        ]
        .into_iter()
        .find(|id| available_formats.iter().any(|f| f.id == *id));
        if let Some(id) = preferred {
            self.queue(ClipboardMessage::SendInitiatePaste(id));
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        tracing::info!(
            format = request.format.value(),
            "RDP client requested clipboard data"
        );
        // The requested format is one WE advertised, not one from
        // `remote_formats` (that list is the client's own clipboard).
        let requested = ClipboardFormat::new(request.format);
        let Some(mime_type) = mime::local_mime_for(&requested) else {
            tracing::warn!(
                format = request.format.value(),
                "unsupported clipboard format requested"
            );
            self.queue(ClipboardMessage::SendFormatData(
                OwnedFormatDataResponse::new_error(),
            ));
            return;
        };
        let events = Arc::clone(&self.events);
        let client = self.client.clone();
        let format_id = request.format;
        tokio::spawn(async move {
            let response = match client.read(mime_type.to_string()).await {
                Some(data) => {
                    tracing::info!(
                        bytes = data.data.len(),
                        format = format_id.value(),
                        "encoding clipboard data for RDP"
                    );
                    match adapter::encode_local_bytes(format_id, mime_type, data.data) {
                        Ok(response) => response,
                        Err(err) => {
                            tracing::warn!(error = %err, "cannot encode clipboard data for RDP");
                            OwnedFormatDataResponse::new_error()
                        }
                    }
                }
                None => {
                    tracing::warn!(
                        format = format_id.value(),
                        "cannot read local clipboard data"
                    );
                    OwnedFormatDataResponse::new_error()
                }
            };
            if let Some(tx) = events.get() {
                if tx
                    .send(ServerEvent::Clipboard(ClipboardMessage::SendFormatData(
                        response,
                    )))
                    .is_err()
                {
                    tracing::error!("RDP event channel closed before clipboard data could be sent");
                }
            } else {
                tracing::error!("RDP event sender not installed; clipboard data cannot be sent");
            }
        });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if response.is_error() {
            tracing::warn!("the RDP clipboard owner could not supply the requested data");
            return;
        }
        // A FormatDataResponse does not carry its format id; it answers the
        // most recent `initiate_paste`. Pick the highest-priority supported
        // format the client advertised in its last FormatList.
        let format = self
            .remote_formats
            .iter()
            .find(|f| f.id == ClipboardFormatId::CF_UNICODETEXT)
            .or_else(|| {
                self.remote_formats
                    .iter()
                    .find(|f| f.id == ClipboardFormatId::CF_DIBV5)
            })
            .or_else(|| {
                self.remote_formats
                    .iter()
                    .find(|f| f.id == ClipboardFormatId::CF_DIB)
            })
            .cloned();
        let Some(format) = format else {
            tracing::warn!("unexpected clipboard data response with no supported remote format");
            return;
        };
        let kind = match adapter::from_rdp_data(&format, response.data()) {
            Ok(Some(kind)) => kind,
            Ok(None) => {
                tracing::warn!(format = format.id.value(), "unsupported clipboard payload");
                return;
            }
            Err(err) => {
                tracing::warn!(error = %err, "cannot decode clipboard payload");
                return;
            }
        };
        // Advertise the same MIME set that carries this kind.
        let formats = match &kind {
            SelectionKind::Text(_) => mime::text_mimes(),
            SelectionKind::Image { .. } => vec![mime::PNG.to_string()],
            _ => Vec::new(),
        };
        let selection = Selection { formats, kind };
        let client = self.client.clone();
        tokio::spawn(async move {
            if !client.publish(selection).await {
                tracing::warn!("the local clipboard refused the RDP clipboard content");
            }
        });
    }

    fn on_file_contents_request(&mut self, _: FileContentsRequest) {
        // P0 has no file transfer; capability bits are off, so this must not
        // be called. Log if a client ignores the negotiation anyway.
        tracing::warn!("file contents requested although file clipboard is not advertised");
    }

    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {
        tracing::debug!("ignoring a file contents response (file transfer not enabled)");
    }

    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
}
