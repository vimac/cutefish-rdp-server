//! CliprdrBackend implementation backed by the local clipboard Client.
//!
//! Text and images travel in both directions. Files use the RDP stream file
//! clipboard: the local side advertises FileGroupDescriptorW and serves
//! FileContentsRequest(SIZE/RANGE) from the cached local paths; incoming files
//! are downloaded to a private temp dir and published as text/uri-list.

use std::sync::{Arc, Mutex, OnceLock};

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_core::impl_as_any;
use ironrdp_server::ServerEvent;
use tokio::sync::{mpsc, watch};

use crate::clipboard::adapter;
use crate::clipboard::bridge::Client;
use crate::clipboard::files;
use crate::clipboard::{mime, FileEntry, Selection, SelectionKind};

type EventSender = Arc<OnceLock<mpsc::UnboundedSender<ServerEvent>>>;
type SharedFiles = Arc<Mutex<Vec<FileEntry>>>;

/// Max bytes of one file we will serve in a single RANGE response.
const MAX_FILE_CHUNK: usize = 4 * 1024 * 1024;

/// Per-connection backend. All callbacks that need to talk to the local
/// clipboard spawn a short task; the shared event sender is captured by clone.
#[derive(Debug)]
pub struct ClipboardBackend {
    events: EventSender,
    client: Client,
    /// Formats the RDP client last advertised (remote copy).
    remote_formats: Vec<ClipboardFormat>,
    /// Format of the most recent `initiate_paste`. FormatDataResponse carries
    /// no format id, so this pins the format even if a new FormatList arrives.
    pending_paste_format: Option<ClipboardFormat>,
    /// Local files backing the advertised FileGroupDescriptorW, indexed to
    /// match the descriptor list sent to the client.
    local_files: SharedFiles,
    /// Signalled on Drop so the broadcast watcher task exits with the connection.
    watcher_stop: watch::Sender<bool>,
}

impl Drop for ClipboardBackend {
    fn drop(&mut self) {
        let _ = self.watcher_stop.send(true);
    }
}

impl_as_any!(ClipboardBackend);

impl ClipboardBackend {
    pub fn new(events: EventSender, client: Client) -> Self {
        Self {
            events,
            client,
            remote_formats: Vec::new(),
            pending_paste_format: None,
            local_files: Arc::new(Mutex::new(Vec::new())),
            watcher_stop: watch::channel(false).0,
        }
    }

    fn queue(&self, message: ClipboardMessage) {
        if let Some(tx) = self.events.get() {
            if let Err(err) = tx.send(ServerEvent::Clipboard(message)) {
                tracing::warn!(error = %err, "cannot queue a clipboard message");
            }
        }
    }

    /// Pin the format we are about to paste, then issue the request.
    fn initiate_paste(&mut self, format: ClipboardFormat) {
        self.pending_paste_format = Some(format.clone());
        self.queue(ClipboardMessage::SendInitiatePaste(format.id));
    }

    /// Advertise a local selection. Files need a different message
    /// (`SendInitiateFileCopy`) that carries the descriptor list itself.
    async fn announce_selection(
        events: EventSender,
        client: Client,
        local_files: SharedFiles,
        selection: Selection,
    ) {
        let is_files = selection
            .formats
            .iter()
            .any(|m| m == mime::URI_LIST || m == mime::GNOME_COPIED);

        if is_files {
            // Read the actual uri-list so we know the real local paths to
            // serve later via FileContentsRequest.
            let Some(data) = client.read(mime::URI_LIST).await else {
                tracing::warn!("cannot read uri-list for a file clipboard selection");
                return;
            };
            let paths = match files::parse_uri_list(&data.data) {
                Ok(paths) => paths,
                Err(err) => {
                    tracing::warn!(error = %err, "cannot parse clipboard uri-list");
                    return;
                }
            };
            let entries = files::entries_from_paths(&paths);
            if entries.is_empty() {
                tracing::warn!("clipboard file selection has no readable files");
                return;
            }
            let descriptors: Vec<FileDescriptor> = entries
                .iter()
                .filter_map(|entry| match files::to_rdp_descriptor(entry) {
                    Ok(d) => Some(d),
                    Err(err) => {
                        tracing::warn!(error = %err, "skipping an unrepresentable clipboard file");
                        None
                    }
                })
                .collect();
            if descriptors.is_empty() {
                return;
            }
            match local_files.lock() {
                Ok(mut guard) => *guard = entries,
                Err(err) => {
                    tracing::warn!(error = %err, "local file cache lock poisoned");
                    return;
                }
            }
            tracing::info!(
                count = descriptors.len(),
                "advertising local clipboard files"
            );
            if let Some(tx) = events.get() {
                let _ = tx.send(ServerEvent::Clipboard(
                    ClipboardMessage::SendInitiateFileCopy(descriptors),
                ));
            }
            return;
        }

        let formats = mime::rdp_formats_for(&selection.formats);
        if formats.is_empty() {
            return;
        }
        if let Ok(mut guard) = local_files.lock() {
            guard.clear();
        }
        tracing::info!(count = formats.len(), "advertising local clipboard formats");
        if let Some(tx) = events.get() {
            let _ = tx.send(ServerEvent::Clipboard(ClipboardMessage::SendInitiateCopy(
                formats,
            )));
        }
    }

    /// Advertise the current local selection to the RDP client.
    fn advertise_local(&self) {
        let events = Arc::clone(&self.events);
        let client = self.client.clone();
        let local_files = Arc::clone(&self.local_files);
        tokio::spawn(async move {
            match client.current().await {
                Some(selection) if !selection.is_empty() => {
                    Self::announce_selection(events, client, local_files, selection).await;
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
        let client = self.client.clone();
        let local_files = Arc::clone(&self.local_files);
        let mut rx = client.subscribe();
        let mut stop = self.watcher_stop.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.changed() => {
                        if *stop.borrow() {
                            tracing::debug!("clipboard watcher stopping with its connection");
                            break;
                        }
                    }
                    received = rx.recv() => match received {
                        Ok(crate::clipboard::bridge::Event::LocalCopy(selection)) => {
                            Self::announce_selection(
                                Arc::clone(&events),
                                client.clone(),
                                Arc::clone(&local_files),
                                selection,
                            )
                            .await;
                        }
                        Ok(crate::clipboard::bridge::Event::Cleared) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            // Rapid clipboard flips overflowed the channel.
                            // Re-read the LATEST state instead of replaying
                            // the stale backlog.
                            tracing::debug!(skipped, "clipboard events lagged; re-syncing");
                            if let Some(selection) = client.current().await {
                                Self::announce_selection(
                                    Arc::clone(&events),
                                    client.clone(),
                                    Arc::clone(&local_files),
                                    selection,
                                )
                                .await;
                            }
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
        });
    }
}

impl CliprdrBackend for ClipboardBackend {
    fn temporary_directory(&self) -> &str {
        // Used by the core library for client->server file downloads.
        static DIR: OnceLock<String> = OnceLock::new();
        DIR.get_or_init(|| super::download_dir().to_str().unwrap_or("/tmp").to_string())
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // Stream file clipboard: we serve local files via FileContentsRequest.
        // No locking (clipDataId) and no huge-file support in this phase.
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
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
        // If the client copied files, paste the FileGroupDescriptorW so the
        // core library parses it and calls on_remote_file_list. The file
        // contents are then fetched lazily when the local app reads them.
        let file_format = available_formats.iter().find(|f| {
            f.name
                .as_ref()
                .map(|n| n.value() == ironrdp_cliprdr::pdu::ClipboardFormatName::FILE_LIST.value())
                .unwrap_or(false)
        });
        if let Some(format) = file_format {
            tracing::info!("remote clipboard has files; requesting the file list");
            self.initiate_paste(format.clone());
            return;
        }
        // Otherwise prefer text, then HTML/bitmap; the core handles the response.
        let html_format = available_formats.iter().find(|f| {
            f.name.as_ref().map(|n| n.value())
                == Some(ironrdp_cliprdr::pdu::ClipboardFormatName::HTML.value())
        });
        let preferred = [
            ClipboardFormatId::CF_UNICODETEXT,
            ClipboardFormatId::CF_DIBV5,
            ClipboardFormatId::CF_DIB,
        ]
        .into_iter()
        .find(|id| available_formats.iter().any(|f| f.id == *id));
        if let Some(format) = html_format {
            self.initiate_paste(format.clone());
        } else if let Some(id) = preferred {
            if let Some(format) = available_formats.iter().find(|f| f.id == id) {
                self.initiate_paste(format.clone());
            }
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
            self.pending_paste_format = None;
            tracing::warn!("the RDP clipboard owner could not supply the requested data");
            return;
        }
        // A FormatDataResponse carries no format id: it answers the most
        // recent initiate_paste. Use the format pinned at request time, not
        // the (possibly replaced) remote_formats list.
        let format = self.pending_paste_format.take();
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
            SelectionKind::Html { .. } => vec![mime::HTML.to_string()],
            _ => Vec::new(),
        };
        let selection = Selection {
            formats,
            kind,
            ..Default::default()
        };
        let client = self.client.clone();
        tokio::spawn(async move {
            if !client.publish(selection).await {
                tracing::warn!("the local clipboard refused the RDP clipboard content");
            }
        });
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let stream_id = request.stream_id;
        let entry = {
            let guard = match self.local_files.lock() {
                Ok(guard) => guard,
                Err(err) => {
                    tracing::warn!(error = %err, "local file cache lock poisoned");
                    self.queue(ClipboardMessage::SendFileContentsResponse(
                        FileContentsResponse::new_error(stream_id),
                    ));
                    return;
                }
            };
            match usize::try_from(request.index)
                .ok()
                .and_then(|i| guard.get(i))
                .cloned()
            {
                Some(entry) => entry,
                None => {
                    tracing::warn!(
                        index = request.index,
                        "file contents requested for an unknown index"
                    );
                    self.queue(ClipboardMessage::SendFileContentsResponse(
                        FileContentsResponse::new_error(stream_id),
                    ));
                    return;
                }
            }
        };
        let Some(path) = entry.path.clone() else {
            tracing::warn!("requested a file with no local path");
            self.queue(ClipboardMessage::SendFileContentsResponse(
                FileContentsResponse::new_error(stream_id),
            ));
            return;
        };

        let events = Arc::clone(&self.events);
        tokio::task::spawn_blocking(move || {
            let response = if request.flags.contains(FileContentsFlags::SIZE) {
                // SIZE: use the size captured at advertisement time so the
                // client's range calculations stay consistent even if the
                // file changed on disk.
                FileContentsResponse::new_size_response(stream_id, entry.size)
            } else if request.flags.contains(FileContentsFlags::RANGE) {
                read_file_range(&path, stream_id, request.position, request.requested_size)
            } else {
                FileContentsResponse::new_error(stream_id)
            };
            if let Some(tx) = events.get() {
                let _ = tx.send(ServerEvent::Clipboard(
                    ClipboardMessage::SendFileContentsResponse(response),
                ));
            }
        });
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        // Handled by the incoming-file downloader (RDP -> local) in mod.rs.
        super::handle_file_contents_response(&response);
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        super::start_incoming_download(
            Arc::clone(&self.events),
            files,
            clip_data_id,
            self.client.clone(),
        );
    }

    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
}

/// Read one RANGE chunk from a local file into a FileContentsResponse.
fn read_file_range(
    path: &std::path::Path,
    stream_id: u32,
    position: u64,
    requested_size: u32,
) -> FileContentsResponse<'static> {
    use std::io::{Read, Seek};
    let max_len = (requested_size as usize).min(MAX_FILE_CHUNK);
    if max_len == 0 {
        return FileContentsResponse::new_error(stream_id);
    }
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "cannot open clipboard file");
            return FileContentsResponse::new_error(stream_id);
        }
    };
    if file.seek(std::io::SeekFrom::Start(position)).is_err() {
        return FileContentsResponse::new_error(stream_id);
    }
    let mut buf = vec![0u8; max_len];
    match file.read(&mut buf) {
        Ok(n) => {
            buf.truncate(n);
            FileContentsResponse::new_data_response(stream_id, buf)
        }
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "cannot read clipboard file");
            FileContentsResponse::new_error(stream_id)
        }
    }
}
