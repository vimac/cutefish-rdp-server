//! CliprdrBackend implementation backed by the local clipboard Client.
//!
//! Text (with HTML) and images travel in both directions, read from the local
//! clipboard only when the client asks. Files use the RDP stream file
//! clipboard: a local copy is advertised as a FileGroupDescriptorW and served
//! from the local paths on request; files the client copies are downloaded to
//! a private directory and published locally as a URI list.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_core::impl_as_any;
use ironrdp_server::ServerEvent;
use tokio::sync::{broadcast, watch, Semaphore};

use crate::clipboard::adapter;
use crate::clipboard::bridge::{Client, Event};
use crate::clipboard::files;
use crate::clipboard::mime;
use crate::clipboard::FileEntry;

use super::download::Downloads;
use super::incoming::{Answer, IncomingPaste};
use super::{DownloadStore, EventSender};

/// Clipboard requests served at once, in either direction. Bounds the pipes,
/// buffers, and blocking threads a misbehaving client can make this server
/// allocate.
const MAX_IN_FLIGHT: usize = 16;
/// Largest RANGE response served in one FileContentsResponse.
const MAX_FILE_CHUNK: usize = 4 * 1024 * 1024;

/// What the backend and the tasks it spawns need: the RDP event queue, the
/// local clipboard, and the local files behind the advertised file list.
#[derive(Debug, Clone)]
struct Shared {
    events: EventSender,
    client: Client,
    downloads: Arc<Downloads>,
    in_flight: Arc<Semaphore>,
    /// Counts the clipboard changes of the connection. Files are fetched in
    /// the background, and a download that outlives the copy it belongs to
    /// must not overwrite what was copied since.
    epoch: Arc<AtomicU64>,
    /// The configured clipboard maximum, in bytes, in every direction.
    max_bytes: u64,
    /// Local files backing the advertised FileGroupDescriptorW, indexed like
    /// the descriptor list sent to the client. Shared behind an `Arc` so a
    /// lock can keep serving a selection after a newer one replaced it.
    local_files: Arc<Mutex<Arc<Vec<FileEntry>>>>,
    /// File selections a peer locked with a Lock Clipboard Data PDU, by
    /// clipDataId. The core routes the peer's requests for a locked id to the
    /// backend; the entries to serve come from here until it unlocks.
    locked_files: Arc<Mutex<HashMap<u32, Arc<Vec<FileEntry>>>>>,
}

impl Shared {
    /// The file entries a FileContentsRequest refers to: the selection a peer
    /// locked when it carries a clipDataId, the current one otherwise.
    fn files_for(&self, data_id: Option<u32>) -> Option<Arc<Vec<FileEntry>>> {
        match data_id {
            Some(id) => self
                .locked_files
                .lock()
                .expect("locked file selections lock poisoned")
                .get(&id)
                .cloned(),
            None => Some(
                self.local_files
                    .lock()
                    .expect("local file cache lock poisoned")
                    .clone(),
            ),
        }
    }

    /// Queue a message for the CLIPRDR channel, or say why that is impossible.
    fn queue(&self, message: ClipboardMessage) {
        let Some(events) = self.events.get() else {
            tracing::error!(
                "the RDP event queue is not installed; a clipboard message cannot be delivered"
            );
            return;
        };
        if let Err(err) = events.send(ServerEvent::Clipboard(message)) {
            tracing::warn!(error = %err, "the RDP connection closed before a clipboard message could be queued");
        }
    }

    /// The clipboard holds something else than it did.
    fn changed(&self) {
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }

    /// Advertise the local clipboard selection, known by the MIME types it
    /// offers. Only the watcher calls this, so advertisements are serialized.
    async fn advertise(&self, formats: Vec<String>) {
        match mime::advertisement_for(&formats) {
            mime::Advertisement::Nothing => {
                tracing::debug!("the local clipboard has nothing RDP can carry");
            }
            mime::Advertisement::Formats(list) => {
                *self
                    .local_files
                    .lock()
                    .expect("local file cache lock poisoned") = Arc::new(Vec::new());
                tracing::debug!(count = list.len(), "advertising local clipboard formats");
                self.queue(ClipboardMessage::SendInitiateCopy(list));
            }
            mime::Advertisement::Files => self.advertise_files().await,
        }
    }

    /// Advertise a local file copy: read its URI list, list the tree, and hand
    /// the descriptors to the client.
    async fn advertise_files(&self) {
        let read = match self.client.read(mime::URI_LIST).await {
            Ok(read) => read,
            Err(err) => {
                tracing::warn!(error = %err, "cannot read the local file selection for RDP");
                return;
            }
        };
        let paths = match files::parse_file_selection(&read.mime_type, &read.data) {
            Ok(paths) => paths,
            Err(err) => {
                tracing::warn!(error = %err, "cannot parse the local file selection for RDP");
                return;
            }
        };
        // Listing a directory tree is blocking I/O.
        let entries =
            match tokio::task::spawn_blocking(move || files::entries_from_paths(&paths)).await {
                Ok(entries) => entries,
                Err(err) => {
                    tracing::warn!(error = %err, "listing the local file selection for RDP failed");
                    return;
                }
            };
        // What fits the configured maximum is what the client may pull; the
        // payload would share the connection with the display stream.
        let total: u64 = entries.iter().map(|entry| entry.size).sum();
        if total > self.max_bytes {
            tracing::warn!(
                total,
                limit = self.max_bytes,
                "the local file selection exceeds the clipboard maximum; it is not advertised"
            );
            return;
        }
        let entries: Vec<FileEntry> = entries
            .into_iter()
            .filter(|entry| {
                let sendable = entry.is_directory || entry.size <= self.max_bytes;
                if !sendable {
                    tracing::warn!(
                        name = %entry.name,
                        size = entry.size,
                        limit = self.max_bytes,
                        "a file of the local selection exceeds the clipboard maximum; it is left out"
                    );
                }
                sendable
            })
            .collect();
        if entries.is_empty() {
            tracing::warn!("the local file selection has nothing this server can send");
            return;
        }
        let descriptors: Vec<FileDescriptor> =
            entries.iter().map(files::to_rdp_descriptor).collect();
        tracing::info!(
            count = descriptors.len(),
            "advertising local clipboard files"
        );
        // Set before the advertisement: FileContentsRequests index into this.
        *self
            .local_files
            .lock()
            .expect("local file cache lock poisoned") = Arc::new(entries);
        self.queue(ClipboardMessage::SendInitiateFileCopy(descriptors));
    }
}

/// Per-connection backend. Callbacks that need the local clipboard hand the
/// work to a short task; nothing here blocks the RDP event loop.
#[derive(Debug)]
pub struct ClipboardBackend {
    shared: Shared,
    incoming: IncomingPaste,
    /// Signalled on Drop so the watcher task exits with the connection.
    watcher_stop: watch::Sender<bool>,
    /// Set by `on_ready`: the first FormatList after the channel becomes ready
    /// announces the clipboard the client already held at connect time, not a
    /// copy made in this session. A file left there (e.g. a large video on a
    /// Mac) is not meant to be fetched, and some clients answer the resulting
    /// request with a malformed FileContentsResponse that kills the whole
    /// connection. Ignore that one initial announcement only.
    initial_announcement: bool,
}

impl Drop for ClipboardBackend {
    fn drop(&mut self) {
        let _ = self.watcher_stop.send(true);
        self.shared.downloads.retire();
    }
}

impl_as_any!(ClipboardBackend);

impl ClipboardBackend {
    pub fn new(
        events: EventSender,
        client: Client,
        downloads: Arc<DownloadStore>,
        max_bytes: u64,
    ) -> Self {
        let epoch = Arc::new(AtomicU64::new(0));
        Self {
            shared: Shared {
                events,
                client,
                downloads: Arc::new(Downloads::new(downloads, Arc::clone(&epoch), max_bytes)),
                in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
                epoch,
                max_bytes,
                local_files: Arc::new(Mutex::new(Arc::new(Vec::new()))),
                locked_files: Arc::new(Mutex::new(HashMap::new())),
            },
            incoming: IncomingPaste::default(),
            watcher_stop: watch::channel(false).0,
            initial_announcement: false,
        }
    }

    /// A permit for serving one request, or `None` when too many are in flight.
    fn acquire(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.shared.in_flight.clone().try_acquire_owned().ok()
    }

    /// Re-advertise whenever the local clipboard changes.
    fn watch_local_changes(&self) {
        let shared = self.shared.clone();
        let mut events = shared.client.subscribe();
        let mut stop = self.watcher_stop.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = stop.changed() => {
                        // The backend is being dropped, or its sender already is.
                        if changed.is_err() || *stop.borrow() {
                            return;
                        }
                    }
                    received = events.recv() => match received {
                        Ok(Event::LocalCopy(formats)) => {
                            shared.changed();
                            shared.advertise(formats).await;
                        }
                        Ok(Event::Replaced) => shared.downloads.retire(),
                        Ok(Event::Cleared) => {
                            // Nothing can be withdrawn from an RDP client's clipboard; a
                            // paste of the stale formats is answered with an error instead.
                            shared.changed();
                            tracing::debug!("the local clipboard was cleared");
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            // Rapid clipboard flips overflowed the channel:
                            // re-read the latest state instead of replaying a stale backlog.
                            shared.changed();
                            tracing::debug!(skipped, "clipboard events lagged; re-reading the local clipboard");
                            match shared.client.current().await {
                                Ok(formats) => shared.advertise(formats).await,
                                Err(err) => tracing::warn!(error = %err, "cannot re-read the local clipboard"),
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                }
            }
        });
    }
}

/// Read one requested representation of the local clipboard and encode it.
async fn serve_format(
    shared: &Shared,
    format: ClipboardFormatId,
    mime_type: &'static str,
) -> OwnedFormatDataResponse {
    let read = match shared.client.read(mime_type).await {
        Ok(read) => read,
        Err(err) => {
            tracing::warn!(error = %err, format = format.value(), "cannot read the local clipboard for the RDP client");
            return OwnedFormatDataResponse::new_error();
        }
    };
    // Converting an image is CPU-bound.
    match tokio::task::spawn_blocking(move || {
        adapter::encode_local(format, &read.mime_type, read.data)
    })
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "cannot encode local clipboard data for RDP");
            OwnedFormatDataResponse::new_error()
        }
        Err(err) => {
            tracing::error!(error = %err, "encoding local clipboard data for RDP failed abruptly");
            OwnedFormatDataResponse::new_error()
        }
    }
}

/// Read one requested RANGE of a local file into a FileContentsResponse.
fn read_file_range(
    entry: &FileEntry,
    request: FileContentsRequest,
) -> FileContentsResponse<'static> {
    use FileContentsFlags as Flags;
    let stream_id = request.stream_id;
    if request.flags.contains(Flags::SIZE) {
        // The size captured at advertisement time keeps the client's range
        // calculations consistent even if the file changed on disk since.
        return FileContentsResponse::new_size_response(stream_id, entry.size);
    }
    if !request.flags.contains(Flags::RANGE) {
        tracing::warn!(flags = ?request.flags, "file contents requested with neither SIZE nor RANGE");
        return FileContentsResponse::new_error(stream_id);
    }
    let max_len = (request.requested_size as usize).min(MAX_FILE_CHUNK);
    let read = || -> io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(&entry.path)?;
        file.seek(SeekFrom::Start(request.position))?;
        let mut buffer = vec![0u8; max_len];
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..]) {
                Ok(0) => break,
                Ok(count) => filled += count,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        buffer.truncate(filled);
        Ok(buffer)
    };
    match read() {
        Ok(data) => FileContentsResponse::new_data_response(stream_id, data),
        Err(err) => {
            tracing::warn!(path = %entry.path.display(), error = %err, "cannot read a local clipboard file for RDP");
            FileContentsResponse::new_error(stream_id)
        }
    }
}

fn labels(formats: &[ClipboardFormat]) -> Vec<String> {
    formats
        .iter()
        .map(|format| {
            format
                .name
                .as_ref()
                .map(|name| name.value().to_string())
                .unwrap_or_else(|| format!("CF_{}", format.id.value()))
        })
        .collect()
}

impl CliprdrBackend for ClipboardBackend {
    fn temporary_directory(&self) -> &str {
        self.shared.downloads.temporary_directory()
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // Stream file clipboard: local files are served via FileContentsRequest.
        // Locking keeps a selection the peer is still reading available after
        // the local clipboard moved on; the peer bounds its own locks.
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
    }

    fn on_ready(&mut self) {
        tracing::info!("CLIPRDR channel ready; watching the local clipboard");
        // The next FormatList is the client's connect-time clipboard. Do not
        // fetch from it (see `initial_announcement`); only copies made after
        // this point are synced into the local clipboard.
        self.initial_announcement = true;
        // The clipboard is not pushed on connect: the client's own FormatList
        // replaces the local clipboard with what the client already has, and
        // advertising on top of that would leave it with a stale format list.
        self.watch_local_changes();
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        tracing::debug!(formats = ?labels(available_formats), "remote clipboard formats changed");
        // Whatever the client's clipboard held before is gone from there, and
        // so is anything still being fetched from it.
        self.shared.changed();
        if self.initial_announcement {
            self.initial_announcement = false;
            // The first FormatList is the clipboard the client already held
            // at connect time, not a copy made in this session. It was never
            // meant to be pasted here. Fetching it — especially a file such as
            // a large video left on a Mac clipboard — is unnecessary and can
            // make some clients answer with a malformed FileContentsResponse
            // that terminates the whole RDP connection. Later, genuine copies
            // are fetched as usual.
            tracing::info!(
                "ignoring the client's initial clipboard announcement (nothing was copied in this session yet)"
            );
            return;
        }
        let now = Instant::now();
        for format in self.incoming.begin(available_formats, now) {
            self.shared
                .queue(ClipboardMessage::SendInitiatePaste(format));
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        // The requested format is one this server advertised.
        let Some(mime_type) = mime::local_mime_for(request.format) else {
            tracing::warn!(
                format = request.format.value(),
                "the RDP client requested a clipboard format this server does not advertise"
            );
            self.shared.queue(ClipboardMessage::SendFormatData(
                OwnedFormatDataResponse::new_error(),
            ));
            return;
        };
        let Some(permit) = self.acquire() else {
            tracing::warn!("too many clipboard requests from the RDP client at once; refusing one");
            self.shared.queue(ClipboardMessage::SendFormatData(
                OwnedFormatDataResponse::new_error(),
            ));
            return;
        };
        let shared = self.shared.clone();
        tokio::spawn(async move {
            let response = serve_format(&shared, request.format, mime_type).await;
            drop(permit);
            shared.queue(ClipboardMessage::SendFormatData(response));
        });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        // A payload above the configured maximum is dropped like one the
        // client could not supply: it would share the connection with the
        // display stream.
        let data = if response.is_error() {
            None
        } else if response.data().len() as u64 > self.shared.max_bytes {
            tracing::warn!(
                bytes = response.data().len(),
                limit = self.shared.max_bytes,
                "the RDP clipboard payload exceeds the clipboard maximum; it is dropped"
            );
            None
        } else {
            Some(response.data())
        };
        match self.incoming.answer(data, Instant::now()) {
            Answer::Waiting => {}
            Answer::Dropped => {
                tracing::warn!(
                    "the RDP client supplied none of the clipboard formats it advertised"
                );
            }
            Answer::Ready(content) => {
                let shared = self.shared.clone();
                tokio::spawn(async move {
                    if let Err(err) = shared.client.publish(content).await {
                        tracing::warn!(error = %err, "cannot make the RDP clipboard content the local selection");
                    }
                });
            }
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let fail = || {
            self.shared
                .queue(ClipboardMessage::SendFileContentsResponse(
                    FileContentsResponse::new_error(request.stream_id),
                ))
        };
        let Some(files) = self.shared.files_for(request.data_id) else {
            tracing::warn!(
                clip_data_id = request.data_id,
                "file contents requested for an unknown clipboard lock"
            );
            fail();
            return;
        };
        let entry = usize::try_from(request.index)
            .ok()
            .and_then(|index| files.get(index))
            .cloned();
        let Some(entry) = entry else {
            tracing::warn!(
                index = request.index,
                clip_data_id = ?request.data_id,
                "file contents requested for an unknown index"
            );
            fail();
            return;
        };
        let Some(permit) = self.acquire() else {
            tracing::warn!("too many clipboard requests from the RDP client at once; refusing one");
            fail();
            return;
        };
        let shared = self.shared.clone();
        tokio::task::spawn_blocking(move || {
            let response = read_file_range(&entry, request);
            drop(permit);
            shared.queue(ClipboardMessage::SendFileContentsResponse(response));
        });
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.shared.downloads.on_response(&response);
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], _: Option<u32>) {
        // Only a list this side asked for is downloaded: a stray one would put
        // files on the local clipboard that nobody copied.
        if !self.incoming.file_list(Instant::now()) {
            return;
        }
        self.shared.downloads.start(
            self.shared.events.clone(),
            self.shared.client.clone(),
            files.to_vec(),
        );
    }

    fn on_lock(&mut self, id: LockDataId) {
        let snapshot: Arc<Vec<FileEntry>> = self
            .shared
            .local_files
            .lock()
            .expect("local file cache lock poisoned")
            .clone();
        tracing::debug!(
            clip_data_id = id.0,
            files = snapshot.len(),
            "the RDP client locked the clipboard file selection"
        );
        self.shared
            .locked_files
            .lock()
            .expect("locked file selections lock poisoned")
            .insert(id.0, snapshot);
    }

    fn on_unlock(&mut self, id: LockDataId) {
        if self
            .shared
            .locked_files
            .lock()
            .expect("locked file selections lock poisoned")
            .remove(&id.0)
            .is_some()
        {
            tracing::debug!(
                clip_data_id = id.0,
                "the RDP client unlocked a file selection"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_cliprdr::pdu::ClipboardFormatName;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::sync::OnceLock;
    use std::time::Duration;
    use tokio::sync::{broadcast, mpsc};

    use crate::clipboard::bridge::Command;
    use crate::clipboard::{Content, ReadData};
    use crate::logging::test_logs;

    /// How long a test waits for something that should happen.
    const WAIT: Duration = Duration::from_secs(5);
    /// How long a test listens for something that must not happen.
    const QUIET: Duration = Duration::from_millis(100);

    fn file_copy() -> ClipboardFormat {
        // The client picks the id of the registered format.
        ClipboardFormat::new(ClipboardFormatId(49161)).with_name(ClipboardFormatName::FILE_LIST)
    }

    fn text_copy() -> ClipboardFormat {
        ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)
    }

    /// A backend with a fake clipboard worker and a fake RDP event queue. The
    /// worker answers reads with a URI list naming a real file, so a local
    /// file copy can be advertised without a Wayland compositor.
    struct Rig {
        backend: Mutex<ClipboardBackend>,
        /// What the backend puts on the RDP event queue.
        events: mpsc::UnboundedReceiver<ServerEvent>,
        /// The contents the backend published on the local clipboard.
        publishes: mpsc::UnboundedReceiver<Content>,
        /// The local clipboard, as the worker would report it.
        local_events: broadcast::Sender<Event>,
        root: PathBuf,
    }

    impl Rig {
        /// `max_bytes` is the clipboard maximum in effect.
        fn new_with_max(max_bytes: u64) -> Self {
            test_logs();
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "cutefish-rdp-backend-test-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let files_seen = Arc::new(AtomicUsize::new(0));
            // Each advertised file selection lists a different file, so a
            // test can tell an old snapshot from the current cache.
            let local_files: Vec<(PathBuf, &'static [u8])> = vec![
                (root.join("first.txt"), b"local"),
                (root.join("second.txt"), b"a-longer-file"),
            ];
            for (path, contents) in &local_files {
                std::fs::write(path, contents).unwrap();
            }
            let (command_tx, mut commands) = mpsc::unbounded_channel::<Command>();
            let (local_events, _) = broadcast::channel(16);
            let (event_tx, events) = mpsc::unbounded_channel::<ServerEvent>();
            let (publish_tx, publishes) = mpsc::unbounded_channel::<Content>();
            let backend = ClipboardBackend::new(
                Arc::new(OnceLock::from(event_tx)),
                Client::new(command_tx, local_events.clone()),
                Arc::new(DownloadStore::new(&root).unwrap()),
                max_bytes,
            );
            // The fake clipboard worker.
            tokio::spawn(async move {
                while let Some(command) = commands.recv().await {
                    match command {
                        Command::Stop => {}
                        Command::Current { reply } => {
                            let _ = reply.send(Ok(mime::text_mimes()));
                        }
                        Command::Read { mime_type, reply } => {
                            let data = if mime::is_files(&mime_type) {
                                let seen = files_seen.fetch_add(1, Ordering::Relaxed);
                                let path = &local_files[seen % local_files.len()].0;
                                files::file_selection(&mime_type, std::slice::from_ref(path))
                                    .unwrap_or_default()
                            } else {
                                b"local".to_vec()
                            };
                            let _ = reply.send(Ok(ReadData { mime_type, data }));
                        }
                        Command::Publish { content, reply } => {
                            let _ = reply.send(Ok(()));
                            let _ = publish_tx.send(content);
                        }
                    }
                }
            });
            Self {
                backend: Mutex::new(backend),
                events,
                publishes,
                local_events,
                root,
            }
        }

        /// A rig with the regular 20 MiB clipboard maximum.
        fn new() -> Self {
            Self::new_with_max(crate::config::DEFAULT_CLIPBOARD_MAX_BYTES)
        }

        fn backend(&self) -> std::sync::MutexGuard<'_, ClipboardBackend> {
            self.backend.lock().expect("backend lock poisoned")
        }

        /// The next message the backend put on the RDP event queue.
        async fn next_event(&mut self) -> ClipboardMessage {
            match tokio::time::timeout(WAIT, self.events.recv()).await {
                Ok(Some(ServerEvent::Clipboard(message))) => message,
                Ok(other) => panic!("expected a clipboard message, got {other:?}"),
                Err(_) => panic!("the backend sent no clipboard message in time"),
            }
        }

        /// Wait for the content the backend publishes on the local clipboard.
        async fn published(&mut self) -> Content {
            match tokio::time::timeout(WAIT, self.publishes.recv()).await {
                Ok(Some(content)) => content,
                Ok(None) => panic!("the backend stopped before publishing"),
                Err(_) => panic!("the backend published nothing in time"),
            }
        }

        fn downloaded_entries(&self) -> usize {
            std::fs::read_dir(
                self.root
                    .join("cutefish-rdp-server")
                    .join("clipboard-files"),
            )
            .map(|entries| entries.count())
            .unwrap_or(0)
        }

        /// Wait until nothing of a download is left.
        async fn assert_discarded(&self) {
            tokio::time::timeout(WAIT, async {
                while self.downloaded_entries() != 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the download was not discarded");
        }

        fn cleanup(&self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Announce a remote file copy and hand over its file list, in the order
    /// the IronRDP core does.
    fn announce_file_copy(rig: &Rig) {
        let mut backend = rig.backend();
        // Consume the connect-time announcement if the channel was marked
        // ready; a real client always sends its stale clipboard first.
        backend.on_remote_copy(&[]);
        backend.on_remote_copy(&[file_copy()]);
        backend.on_remote_file_list(&[FileDescriptor::new("old.txt").with_file_size(3)], None);
    }

    /// Answer the pending file size request and return the range request that
    /// follows it.
    async fn answer_size_with(rig: &mut Rig, size: u64) -> FileContentsRequest {
        let ClipboardMessage::SendFileContentsRequest(request) = rig.next_event().await else {
            panic!("expected the file size request");
        };
        assert!(request.flags.contains(FileContentsFlags::SIZE));
        rig.backend()
            .on_file_contents_response(FileContentsResponse::new_size_response(
                request.stream_id,
                size,
            ));
        let ClipboardMessage::SendFileContentsRequest(request) = rig.next_event().await else {
            panic!("expected the file range request");
        };
        assert!(request.flags.contains(FileContentsFlags::RANGE));
        request
    }

    #[tokio::test]
    async fn the_connect_time_clipboard_is_not_fetched() {
        let mut rig = Rig::new();
        // CLIPRDR ready, then the client's connect-time clipboard announces a
        // file (e.g. a video left on a Mac clipboard). It was never copied in
        // this session, so nothing must be requested from it.
        rig.backend().on_ready();
        rig.backend().on_remote_copy(&[file_copy()]);
        rig.backend()
            .on_remote_file_list(&[FileDescriptor::new("video.mp4").with_file_size(99)], None);
        assert!(
            rig.events.try_recv().is_err(),
            "the initial clipboard announcement must not be fetched"
        );

        // A genuine copy after connect is fetched as usual.
        announce_file_copy(&rig);
        let event = rig.next_event().await;
        assert!(
            matches!(event, ClipboardMessage::SendInitiatePaste(_)),
            "a later copy must be requested"
        );
    }

    #[tokio::test]
    async fn a_remote_file_copy_is_downloaded_and_published() {
        let mut rig = Rig::new();
        announce_file_copy(&rig);
        assert!(matches!(
            rig.next_event().await,
            ClipboardMessage::SendInitiatePaste(id) if id == file_copy().id
        ));
        let range = answer_size_with(&mut rig, 3).await;
        rig.backend()
            .on_file_contents_response(FileContentsResponse::new_data_response(
                range.stream_id,
                b"old".to_vec(),
            ));
        let Content::Files { roots } = rig.published().await else {
            panic!("expected the downloaded files");
        };
        assert_eq!(std::fs::read(&roots[0]).unwrap(), b"old");
        assert_eq!(rig.downloaded_entries(), 1);

        // The connection keeps working after the file copy.
        rig.backend().on_remote_copy(&[text_copy()]);
        assert!(matches!(
            rig.next_event().await,
            ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT)
        ));
        rig.backend()
            .on_format_data_response(FormatDataResponse::new_unicode_string("hi"));
        assert_eq!(
            rig.published().await,
            Content::RichText {
                text: Some("hi".into()),
                html: None
            }
        );
        rig.cleanup();
    }

    #[tokio::test]
    async fn a_file_list_nobody_asked_for_is_not_downloaded() {
        let mut rig = Rig::new();
        rig.backend()
            .on_remote_file_list(&[FileDescriptor::new("stray.txt").with_file_size(3)], None);
        assert!(tokio::time::timeout(QUIET, rig.events.recv())
            .await
            .is_err());
        assert_eq!(rig.downloaded_entries(), 0);
        rig.cleanup();
    }

    #[tokio::test]
    async fn a_download_that_outlives_a_newer_remote_copy_is_discarded() {
        let mut rig = Rig::new();
        announce_file_copy(&rig);
        // The client's clipboard moves on before the download has even been
        // scheduled, so it is dropped whole: no file request is ever made.
        rig.backend().on_remote_copy(&[text_copy()]);
        rig.backend()
            .on_format_data_response(FormatDataResponse::new_unicode_string("newer"));
        assert!(matches!(
            rig.next_event().await,
            ClipboardMessage::SendInitiatePaste(id) if id == file_copy().id
        ));
        assert!(matches!(
            rig.next_event().await,
            ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT)
        ));
        // The newer copy is the one that reaches the local clipboard.
        assert_eq!(
            rig.published().await,
            Content::RichText {
                text: Some("newer".into()),
                html: None
            }
        );
        rig.assert_discarded().await;
        assert!(tokio::time::timeout(QUIET, rig.publishes.recv())
            .await
            .is_err());
        rig.cleanup();
    }

    #[tokio::test]
    async fn a_download_that_outlives_a_local_copy_is_discarded() {
        let mut rig = Rig::new();
        rig.backend().on_ready();
        announce_file_copy(&rig);
        // The user copies something locally while the files are still fetched.
        rig.local_events
            .send(Event::LocalCopy(mime::text_mimes()))
            .expect("the watcher listens");
        // The local copy wins before the download has even been scheduled, so
        // it is dropped whole: no file request is ever made. What the client
        // sees is the file copy's paste request and the local copy's
        // advertisement, in either order.
        let mut advertised = false;
        let mut pasted = false;
        for _ in 0..2 {
            match rig.next_event().await {
                ClipboardMessage::SendInitiatePaste(id) => {
                    assert_eq!(id, file_copy().id);
                    pasted = true;
                }
                ClipboardMessage::SendInitiateCopy(formats) => {
                    assert!(formats
                        .iter()
                        .any(|format| format.id == ClipboardFormatId::CF_UNICODETEXT));
                    advertised = true;
                }
                other => panic!("unexpected message {other:?}"),
            }
        }
        assert!(
            advertised && pasted,
            "pasted={pasted} advertised={advertised}"
        );
        rig.assert_discarded().await;
        assert!(tokio::time::timeout(QUIET, rig.publishes.recv())
            .await
            .is_err());
        rig.cleanup();
    }

    #[tokio::test]
    async fn a_remote_payload_over_the_clipboard_maximum_is_dropped() {
        let mut rig = Rig::new_with_max(4);
        rig.backend().on_remote_copy(&[text_copy()]);
        assert!(matches!(
            rig.next_event().await,
            ClipboardMessage::SendInitiatePaste(ClipboardFormatId::CF_UNICODETEXT)
        ));
        // The text is 5 bytes long; the maximum is 4. It counts as one the
        // client could not supply, so the copy ends without content.
        rig.backend()
            .on_format_data_response(FormatDataResponse::new_unicode_string("5byte"));
        assert!(tokio::time::timeout(QUIET, rig.publishes.recv())
            .await
            .is_err());
        rig.cleanup();
    }

    #[tokio::test]
    async fn a_local_file_selection_over_the_clipboard_maximum_is_not_advertised() {
        let mut rig = Rig::new_with_max(4);
        rig.backend().on_ready();
        // The fake worker serves a 5-byte local file; 5 > 4.
        rig.local_events
            .send(Event::LocalCopy(mime::file_mimes()))
            .expect("the watcher listens");
        // The advertisement never shows up in the window; other messages are tolerated.
        let mut advertised = false;
        let _ = tokio::time::timeout(QUIET, async {
            loop {
                match rig.next_event().await {
                    ClipboardMessage::SendInitiateFileCopy(_) => advertised = true,
                    ClipboardMessage::SendInitiatePaste(_) => {}
                    other => panic!("unexpected message {other:?}"),
                }
            }
        })
        .await;
        assert!(!advertised, "an oversized selection was advertised");
        rig.cleanup();
    }

    /// Advertise a local file copy through the watcher and return the size
    /// the backend answers for `index`, with and without a lock id.
    async fn advertised_size(rig: &mut Rig, index: usize, data_id: Option<u32>) -> Option<u64> {
        rig.local_events
            .send(Event::LocalCopy(mime::file_mimes()))
            .expect("the watcher listens");
        loop {
            if let ClipboardMessage::SendInitiateFileCopy(_) = rig.next_event().await {
                break;
            }
        }
        rig.backend().on_file_contents_request(FileContentsRequest {
            stream_id: 1,
            index: index as i32,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id,
        });
        match rig.next_event().await {
            ClipboardMessage::SendFileContentsResponse(response) if !response.is_error() => {
                Some(response.data_as_size().expect("a size response"))
            }
            ClipboardMessage::SendFileContentsResponse(_) => None,
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_lock_keeps_serving_a_selection_after_a_newer_copy_replaces_it() {
        let mut rig = Rig::new();
        assert!(rig
            .backend()
            .client_capabilities()
            .contains(ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA));
        rig.backend().on_ready();
        // First selection: first.txt (5 bytes).
        assert_eq!(advertised_size(&mut rig, 0, None).await, Some(5));
        // The peer locks it, then the user copies a different file.
        rig.backend().on_lock(LockDataId(7));
        assert_eq!(advertised_size(&mut rig, 0, None).await, Some(13));
        // Requests carrying the lock id are still served from the snapshot;
        // the core validated the index against its own snapshot already.
        assert_eq!(advertised_size(&mut rig, 0, Some(7)).await, Some(5));
        assert_eq!(advertised_size(&mut rig, 0, Some(8)).await, None);
        // Unlocking releases the snapshot.
        rig.backend().on_unlock(LockDataId(7));
        assert_eq!(advertised_size(&mut rig, 0, Some(7)).await, None);
        rig.cleanup();
    }
}
