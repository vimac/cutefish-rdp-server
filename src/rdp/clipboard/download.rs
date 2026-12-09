//! Downloads files the RDP client copied into a private directory, then
//! publishes them locally as a URI list.
//!
//! RDP file transfer is request/response driven: this side sends a
//! FileContentsRequest (SIZE, then RANGE chunks) and the client answers with a
//! FileContentsResponse. Files are fetched one at a time on stream ids whose
//! reply slots belong to this connection. A download takes as long as its
//! files are big, so it is abandoned as soon as the clipboard changes
//! meanwhile: what was copied since is the newer content.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor,
};
use ironrdp_core::IntoOwned;
use ironrdp_server::ServerEvent;
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;

use crate::clipboard::bridge::Client;
use crate::clipboard::files;
use crate::clipboard::Content;
use crate::error::{Error, Result};

use super::{DownloadStore, EventSender};

/// Bytes requested per RANGE chunk.
const CHUNK_SIZE: u32 = 4 * 1024 * 1024;
/// How long to wait for one FileContentsResponse. The IronRDP core forgets a
/// request it carries for its own 60 s and answers it with an error itself;
/// the same deadline here keeps a download from depending on that timer.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a replaced download is kept: a local file manager may still be
/// pasting from it.
const RETIRE_GRACE: Duration = Duration::from_secs(60);

type Waiters = HashMap<u32, oneshot::Sender<FileContentsResponse<'static>>>;

/// What became of one entry of the selection.
#[derive(Debug, PartialEq, Eq)]
enum Fetched {
    Stored,
    /// The clipboard changed while the entry was fetched, so the whole
    /// download is out of date.
    Superseded,
}

/// Download state of one RDP connection.
#[derive(Debug)]
pub struct Downloads {
    store: Arc<DownloadStore>,
    /// Counts the clipboard changes of the connection, shared with the
    /// backend. A download belongs to the value current when it starts.
    epoch: Arc<AtomicU64>,
    /// Largest file, and largest selection in total, accepted from the
    /// client: the configured clipboard maximum. Downloads sit in RAM (see
    /// [`DownloadStore`]), and the sizes the client declares are not trusted,
    /// so the bytes actually received are counted against it too.
    max_bytes: u64,
    /// Stream id of the next FileContentsRequest this connection sends.
    next_stream_id: AtomicU32,
    /// Reply slots of the requests in flight, by stream id.
    waiters: Mutex<Waiters>,
    /// Directory of the file selection that is on the local clipboard right now.
    active: Mutex<Option<PathBuf>>,
}

impl Downloads {
    pub fn new(store: Arc<DownloadStore>, epoch: Arc<AtomicU64>, max_bytes: u64) -> Self {
        Self {
            store,
            epoch,
            max_bytes,
            next_stream_id: AtomicU32::new(1),
            waiters: Mutex::new(HashMap::new()),
            active: Mutex::new(None),
        }
    }

    /// Whether the clipboard still is what it was when the download started.
    fn is_current(&self, epoch: u64) -> bool {
        self.epoch.load(Ordering::Relaxed) == epoch
    }

    fn waiters(&self) -> MutexGuard<'_, Waiters> {
        self.waiters
            .lock()
            .expect("clipboard download waiters lock poisoned")
    }

    fn active(&self) -> MutexGuard<'_, Option<PathBuf>> {
        self.active
            .lock()
            .expect("clipboard download directory lock poisoned")
    }

    /// The download directory as the IronRDP core wants to know it.
    pub fn temporary_directory(&self) -> &str {
        self.store.path()
    }

    /// Route a FileContentsResponse to the request waiting on its stream id.
    pub fn on_response(&self, response: &FileContentsResponse<'_>) {
        let stream_id = response.stream_id();
        match self.waiters().remove(&stream_id) {
            Some(reply) => {
                let _ = reply.send(response.clone().into_owned());
            }
            None => tracing::debug!(
                stream_id,
                "ignoring a file contents response that matches no request"
            ),
        }
    }

    /// Bring the files the client just copied to the local clipboard.
    pub fn start(
        self: &Arc<Self>,
        events: EventSender,
        client: Client,
        files: Vec<FileDescriptor>,
    ) {
        if files.is_empty() {
            return;
        }
        let epoch = self.epoch.load(Ordering::Relaxed);
        let downloads = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(err) = downloads.receive(events, client, &files, epoch).await {
                tracing::warn!(
                    error = %err,
                    "cannot bring the files the RDP client copied to the local clipboard"
                );
            }
        });
    }

    async fn receive(
        &self,
        events: EventSender,
        client: Client,
        files: &[FileDescriptor],
        epoch: u64,
    ) -> Result<()> {
        const OPERATION: &str = "download the files the RDP client copied";
        let total: u64 = files.iter().filter_map(|file| file.file_size).sum();
        if total > self.max_bytes {
            return Err(clipboard(
                OPERATION,
                format!(
                    "the selection is {total} bytes in total, above the {}-byte limit; nothing was downloaded",
                    self.max_bytes
                ),
            ));
        }
        let dir = self.store.new_dir();
        tokio::fs::create_dir_all(&dir).await.map_err(|err| {
            clipboard(OPERATION, format!("cannot create {}: {err}", dir.display()))
        })?;

        let mut roots = Vec::new();
        let mut failed = 0usize;
        let mut written = 0u64;
        let mut superseded = false;
        for (index, descriptor) in files.iter().enumerate() {
            if !self.is_current(epoch) {
                superseded = true;
                break;
            }
            // Validated before anything is touched: a remote path never
            // escapes the private directory. A rejected entry keeps its index,
            // which the client's requests refer to.
            let Some(target) = files::safe_remote_path(
                &dir,
                descriptor.relative_path.as_deref(),
                &descriptor.name,
            ) else {
                tracing::warn!(name = %descriptor.name, "rejected an unsafe path in the RDP file selection");
                failed += 1;
                continue;
            };
            let received: Result<Fetched> = if is_directory(descriptor) {
                tokio::fs::create_dir_all(&target)
                    .await
                    .map(|()| Fetched::Stored)
                    .map_err(|err| {
                        clipboard(
                            OPERATION,
                            format!("cannot create {}: {err}", target.display()),
                        )
                    })
            } else {
                fetch_file(
                    self,
                    &events,
                    index,
                    descriptor,
                    &target,
                    &mut written,
                    epoch,
                )
                .await
            };
            match received {
                Ok(Fetched::Stored) if is_root(descriptor) => roots.push(target),
                Ok(Fetched::Stored) => {}
                Ok(Fetched::Superseded) => {
                    superseded = true;
                    break;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "skipping a file of the RDP selection");
                    failed += 1;
                }
            }
        }
        if superseded || !self.is_current(epoch) {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            tracing::info!(
                "the clipboard changed while the files the RDP client copied were downloaded; discarding them"
            );
            return Ok(());
        }
        if roots.is_empty() {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(clipboard(
                OPERATION,
                "none of the files could be downloaded",
            ));
        }
        self.activate(&dir);
        if let Err(err) = client.publish(Content::Files { roots }).await {
            self.retire();
            return Err(clipboard(
                OPERATION,
                format!("the local clipboard did not take the file list: {err}"),
            ));
        }
        tracing::info!(
            files = files.len().saturating_sub(failed),
            failed,
            "downloaded the files the RDP client copied"
        );
        Ok(())
    }

    /// `dir` is now the selection on the local clipboard; the previous one is
    /// no longer pasted from.
    fn activate(&self, dir: &Path) {
        let previous = self.active().replace(dir.to_path_buf());
        self.discard(previous);
    }

    /// The selection that referred to the current download is gone.
    pub(super) fn retire(&self) {
        self.discard(self.active().take());
    }

    fn discard(&self, dir: Option<PathBuf>) {
        if let Some(dir) = dir {
            self.store.remove_after(dir, RETIRE_GRACE);
        }
    }

    /// Send one FileContentsRequest and wait for its response.
    async fn request(
        &self,
        events: &EventSender,
        request: FileContentsRequest,
    ) -> Result<FileContentsResponse<'static>> {
        const OPERATION: &str = "fetch file contents from the RDP client";
        let stream_id = request.stream_id;
        let (reply, answer) = oneshot::channel();
        self.waiters().insert(stream_id, reply);
        // `SendError` would carry the whole event back, so only the outcome is kept.
        let queued = events.get().map(|events| {
            events
                .send(ServerEvent::Clipboard(
                    ClipboardMessage::SendFileContentsRequest(request),
                ))
                .is_ok()
        });
        if queued != Some(true) {
            self.waiters().remove(&stream_id);
            return Err(clipboard(OPERATION, "the RDP connection is closing"));
        }
        let reason = match tokio::time::timeout(RESPONSE_TIMEOUT, answer).await {
            Ok(Ok(response)) => return Ok(response),
            // A reply slot is only dropped unanswered when the request is abandoned.
            Ok(Err(_)) => "the file contents request was abandoned",
            Err(_) => "the client did not answer in time",
        };
        self.waiters().remove(&stream_id);
        Err(clipboard(OPERATION, reason))
    }

    async fn file_size(&self, events: &EventSender, stream_id: u32, index: i32) -> Result<u64> {
        self.request(
            events,
            FileContentsRequest {
                stream_id,
                index,
                flags: FileContentsFlags::SIZE,
                position: 0,
                requested_size: 8,
                // The IronRDP core attaches the clipboard lock itself when one is negotiated.
                data_id: None,
            },
        )
        .await?
        .data_as_size()
        .map_err(|_| {
            clipboard(
                "download a file the RDP client copied",
                "the client reported no usable file size",
            )
        })
    }
}

/// Fetch one file into `target`. `written` counts the bytes received for the
/// whole selection so far, since the declared sizes are not trusted.
async fn fetch_file(
    downloads: &Downloads,
    events: &EventSender,
    index: usize,
    descriptor: &FileDescriptor,
    target: &Path,
    written: &mut u64,
    epoch: u64,
) -> Result<Fetched> {
    const OPERATION: &str = "download a file the RDP client copied";
    let name = &descriptor.name;
    let index = index as i32;
    let stream_id = downloads.next_stream_id.fetch_add(1, Ordering::Relaxed);
    let size = downloads.file_size(events, stream_id, index).await?;
    if size > downloads.max_bytes {
        return Err(clipboard(
            OPERATION,
            format!(
                "`{name}` is {size} bytes, above the {}-byte limit",
                downloads.max_bytes
            ),
        ));
    }
    if !downloads.is_current(epoch) {
        return Ok(Fetched::Superseded);
    }
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|err| {
            clipboard(
                OPERATION,
                format!("cannot create {}: {err}", parent.display()),
            )
        })?;
    }
    let mut file = tokio::fs::File::create(target).await.map_err(|err| {
        clipboard(
            OPERATION,
            format!("cannot create {}: {err}", target.display()),
        )
    })?;
    let mut offset = 0u64;
    let received = async {
        while offset < size {
            if !downloads.is_current(epoch) {
                return Ok(Fetched::Superseded);
            }
            // The remainder is at least one byte and, truncated here, never
            // above CHUNK_SIZE: sizes beyond a chunk are fetched in chunks.
            let want = u32::try_from((size - offset).min(u64::from(CHUNK_SIZE)))
                .expect("the chunk is bounded by CHUNK_SIZE");
            let chunk = downloads
                .request(
                    events,
                    FileContentsRequest {
                        stream_id,
                        index,
                        flags: FileContentsFlags::RANGE,
                        position: offset,
                        requested_size: want,
                        data_id: None,
                    },
                )
                .await?;
            let data = chunk.data();
            if data.is_empty() || data.len() as u64 > u64::from(want) {
                return Err(clipboard(
                    OPERATION,
                    format!("`{name}`: the client returned an invalid chunk at offset {offset}"),
                ));
            }
            *written += data.len() as u64;
            if *written > downloads.max_bytes {
                return Err(clipboard(
                    OPERATION,
                    format!(
                        "the selection exceeds the {}-byte limit",
                        downloads.max_bytes
                    ),
                ));
            }
            file.write_all(data)
                .await
                .map_err(|err| clipboard(OPERATION, format!("cannot write `{name}`: {err}")))?;
            offset += data.len() as u64;
        }
        file.flush()
            .await
            .map_err(|err| clipboard(OPERATION, format!("cannot write `{name}`: {err}")))?;
        Ok(Fetched::Stored)
    }
    .await;
    match received {
        Ok(Fetched::Stored) => Ok(Fetched::Stored),
        other => {
            // Half a file is of no use to a local paste.
            let _ = tokio::fs::remove_file(target).await;
            other
        }
    }
}

fn is_directory(descriptor: &FileDescriptor) -> bool {
    descriptor
        .attributes
        .is_some_and(|attributes| attributes.contains(ClipboardFileAttributes::DIRECTORY))
}

fn is_root(descriptor: &FileDescriptor) -> bool {
    descriptor
        .relative_path
        .as_deref()
        .is_none_or(str::is_empty)
}

fn clipboard(operation: &'static str, reason: impl std::fmt::Display) -> Error {
    Error::Clipboard {
        operation,
        reason: reason.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;
    use tokio::sync::mpsc;

    use crate::clipboard::bridge::Command;
    use crate::logging::test_logs;

    fn descriptor(name: &str, relative_path: Option<&str>, size: u64) -> FileDescriptor {
        let descriptor = FileDescriptor::new(name).with_file_size(size);
        match relative_path {
            Some(path) => descriptor.with_relative_path(path),
            None => descriptor,
        }
    }

    fn directory(name: &str) -> FileDescriptor {
        descriptor(name, None, 0).with_attributes(ClipboardFileAttributes::DIRECTORY)
    }

    /// A download with its RDP event queue answered from memory, and a
    /// clipboard worker that accepts every publish.
    struct Harness {
        downloads: Arc<Downloads>,
        events: mpsc::UnboundedSender<ServerEvent>,
    }

    impl Harness {
        /// `contents` is served by file index; `sizes` is what SIZE requests
        /// are answered with. When `supersede_at` is set, the clipboard
        /// changes while that request (counted from 0) is being answered.
        /// `max_bytes` is the clipboard maximum in effect.
        fn with(
            contents: Vec<Vec<u8>>,
            sizes: Vec<u64>,
            supersede_at: Option<usize>,
            max_bytes: u64,
        ) -> Self {
            test_logs();
            let (events, mut event_rx) = mpsc::unbounded_channel::<ServerEvent>();
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "cutefish-rdp-download-test-{}-{id}",
                std::process::id()
            ));
            let store = Arc::new(DownloadStore::new(&root).unwrap());
            let epoch = Arc::new(AtomicU64::new(0));
            let downloads = Arc::new(Downloads::new(
                Arc::clone(&store),
                Arc::clone(&epoch),
                max_bytes,
            ));
            // The RDP client.
            tokio::spawn({
                let downloads = Arc::clone(&downloads);
                let epoch = Arc::clone(&epoch);
                async move {
                    let mut served = 0usize;
                    while let Some(ServerEvent::Clipboard(
                        ClipboardMessage::SendFileContentsRequest(request),
                    )) = event_rx.recv().await
                    {
                        if supersede_at == Some(served) {
                            epoch.fetch_add(1, Ordering::Relaxed);
                        }
                        served += 1;
                        let response = if request.flags.contains(FileContentsFlags::SIZE) {
                            FileContentsResponse::new_size_response(
                                request.stream_id,
                                sizes[request.index as usize],
                            )
                        } else {
                            let content = &contents[request.index as usize];
                            let start = request.position as usize;
                            let end = start
                                .saturating_add(request.requested_size as usize)
                                .min(content.len());
                            FileContentsResponse::new_data_response(
                                request.stream_id,
                                content[start..end].to_vec(),
                            )
                        };
                        downloads.on_response(&response);
                    }
                }
            });
            Self { downloads, events }
        }

        fn new(contents: Vec<Vec<u8>>, sizes: Vec<u64>) -> Self {
            Self::with(
                contents,
                sizes,
                None,
                crate::config::DEFAULT_CLIPBOARD_MAX_BYTES,
            )
        }

        /// A harness with a small clipboard maximum, for the limit tests.
        fn capped(contents: Vec<Vec<u8>>, sizes: Vec<u64>, max_bytes: u64) -> Self {
            Self::with(contents, sizes, None, max_bytes)
        }

        /// Run a selection to the point where it is published (`Some`) or
        /// given up on (`None`).
        async fn receive(&self, files: Vec<FileDescriptor>) -> Option<Content> {
            let (commands, mut command_rx) = mpsc::unbounded_channel::<Command>();
            let (event_tx, _event_rx) = tokio::sync::broadcast::channel(4);
            let events: EventSender = Arc::new(OnceLock::from(self.events.clone()));
            self.downloads
                .start(events, Client::new(commands, event_tx), files);
            match command_rx.recv().await {
                Some(Command::Publish { content, reply }) => {
                    let _ = reply.send(Ok(()));
                    Some(content)
                }
                // The download ended without publishing and dropped its client.
                other => {
                    assert!(other.is_none(), "unexpected clipboard command {other:?}");
                    None
                }
            }
        }

        fn downloaded_entries(&self) -> usize {
            std::fs::read_dir(&self.downloads.store.root)
                .map(|entries| entries.count())
                .unwrap_or(0)
        }

        fn cleanup(&self) {
            let _ = std::fs::remove_dir_all(&self.downloads.store.root);
        }
    }

    #[tokio::test]
    async fn a_tree_is_downloaded_and_published_by_its_roots() {
        let harness = Harness::new(
            vec![b"top".to_vec(), Vec::new(), b"nested".to_vec()],
            vec![3, 0, 6],
        );
        let published = harness
            .receive(vec![
                descriptor("top.txt", None, 3),
                directory("d"),
                descriptor("nested.txt", Some("d"), 6),
            ])
            .await
            .expect("the selection is published");
        let Content::Files { roots } = &published else {
            panic!("expected files, got {published:?}");
        };
        let dir = roots[0]
            .parent()
            .expect("a root has a parent")
            .to_path_buf();
        assert_eq!(std::fs::read(dir.join("top.txt")).unwrap(), b"top");
        assert_eq!(
            std::fs::read(dir.join("d").join("nested.txt")).unwrap(),
            b"nested"
        );
        let names: Vec<&str> = roots
            .iter()
            .filter_map(|root| root.file_name())
            .map(|n| n.to_str().unwrap())
            .collect();
        assert_eq!(names, ["top.txt", "d"]);
        harness.cleanup();
    }

    #[tokio::test]
    async fn a_selection_over_the_total_limit_is_refused_without_a_single_request() {
        let harness = Harness::capped(vec![Vec::new()], vec![0], 1000);
        let published = harness
            .receive(vec![descriptor("big.bin", None, 1001)])
            .await;
        assert!(published.is_none());
        assert_eq!(harness.downloaded_entries(), 0);
        harness.cleanup();
    }

    #[tokio::test]
    async fn a_file_larger_than_declared_is_refused_and_leaves_nothing_behind() {
        // The descriptor promises 10 bytes; the SIZE answer says otherwise.
        let harness = Harness::capped(vec![Vec::new()], vec![1001], 1000);
        let published = harness.receive(vec![descriptor("big.bin", None, 10)]).await;
        assert!(published.is_none());
        assert_eq!(harness.downloaded_entries(), 0);
        harness.cleanup();
    }

    #[tokio::test]
    async fn an_unsafe_entry_is_skipped_and_the_indexes_stay_aligned() {
        let harness = Harness::new(
            vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()],
            vec![3, 3, 5],
        );
        let published = harness
            .receive(vec![
                descriptor("one.txt", None, 3),
                descriptor("../escape", None, 3),
                descriptor("three.txt", Some("d"), 5),
            ])
            .await
            .expect("the selection is published");
        let Content::Files { roots } = &published else {
            panic!("expected files, got {published:?}");
        };
        let dir = roots[0]
            .parent()
            .expect("a root has a parent")
            .to_path_buf();
        assert_eq!(std::fs::read(dir.join("one.txt")).unwrap(), b"one");
        // The third descriptor was asked for by its own index, not one shifted by the rejected entry.
        assert_eq!(
            std::fs::read(dir.join("d").join("three.txt")).unwrap(),
            b"three"
        );
        assert!(!dir.join("escape").exists());
        assert_eq!(roots.len(), 1);
        harness.cleanup();
    }

    #[tokio::test]
    async fn a_file_split_over_several_chunks_is_written_whole() {
        let content: Vec<u8> = (0..=255u8)
            .cycle()
            .take(CHUNK_SIZE as usize + 12345)
            .collect();
        let harness = Harness::new(vec![content.clone()], vec![content.len() as u64]);
        let published = harness
            .receive(vec![descriptor("whole.bin", None, content.len() as u64)])
            .await
            .expect("the selection is published");
        let Content::Files { roots } = &published else {
            panic!("expected files, got {published:?}");
        };
        assert_eq!(std::fs::read(&roots[0]).unwrap(), content);
        harness.cleanup();
    }

    #[tokio::test]
    async fn a_download_is_discarded_when_the_clipboard_changes_meanwhile() {
        // Before the first file: nothing is downloaded at all.
        let harness = Harness::with(
            vec![b"one".to_vec(), b"two".to_vec()],
            vec![3, 3],
            Some(0),
            crate::config::DEFAULT_CLIPBOARD_MAX_BYTES,
        );
        let published = harness
            .receive(vec![
                descriptor("one.txt", None, 3),
                descriptor("two.txt", None, 3),
            ])
            .await;
        assert!(
            published.is_none(),
            "a superseded download must not be published"
        );
        assert_eq!(harness.downloaded_entries(), 0);
        harness.cleanup();

        // Between the second file's size and its contents: the first file is
        // discarded with it.
        let harness = Harness::with(
            vec![b"one".to_vec(), b"two".to_vec()],
            vec![3, 3],
            Some(2),
            crate::config::DEFAULT_CLIPBOARD_MAX_BYTES,
        );
        let published = harness
            .receive(vec![
                descriptor("one.txt", None, 3),
                descriptor("two.txt", None, 3),
            ])
            .await;
        assert!(published.is_none());
        assert_eq!(harness.downloaded_entries(), 0);
        harness.cleanup();

        // In the middle of a file: the partial file goes with the download.
        let content = vec![5; CHUNK_SIZE as usize + 10];
        let harness = Harness::with(
            vec![content],
            vec![CHUNK_SIZE as u64 + 10],
            Some(1),
            crate::config::DEFAULT_CLIPBOARD_MAX_BYTES,
        );
        let published = harness
            .receive(vec![descriptor("split.bin", None, CHUNK_SIZE as u64 + 10)])
            .await;
        assert!(published.is_none());
        assert_eq!(harness.downloaded_entries(), 0);
        harness.cleanup();
    }

    #[tokio::test]
    async fn a_response_nobody_waits_for_is_ignored() {
        let harness = Harness::new(vec![Vec::new()], vec![0]);
        harness
            .downloads
            .on_response(&FileContentsResponse::new_error(42));
        harness.cleanup();
    }

    #[tokio::test]
    async fn a_download_is_removed_after_its_grace_period() {
        let harness = Harness::new(vec![b"x".to_vec()], vec![1]);
        let published = harness
            .receive(vec![descriptor("x.txt", None, 1)])
            .await
            .expect("the selection is published");
        let Content::Files { roots } = published else {
            panic!("expected files");
        };
        let dir = roots[0]
            .parent()
            .expect("a root has a parent")
            .to_path_buf();
        assert!(dir.exists());
        harness
            .downloads
            .store
            .remove_after(dir.clone(), Duration::ZERO);
        let give_up = std::time::Instant::now() + Duration::from_secs(5);
        while dir.exists() {
            assert!(
                std::time::Instant::now() < give_up,
                "the download was not removed"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        harness.cleanup();
    }
}
