//! Download files offered by an RDP client into a private temp directory,
//! then publish them locally as `text/uri-list`.
//!
//! RDP file transfer is request/response driven: we send a FileContentsRequest
//! (SIZE then RANGE chunks) and the client answers via FileContentsResponse.
//! A coordinator task drives one file at a time; a global map routes each
//! response (keyed by stream_id) to the task that is waiting for it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use ironrdp_cliprdr::backend::ClipboardMessage;
use ironrdp_cliprdr::pdu::{
    FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor,
};
use ironrdp_core::IntoOwned;
use ironrdp_server::ServerEvent;
use tokio::sync::{mpsc, oneshot};

use crate::clipboard::bridge::Client;
use crate::clipboard::files;
use crate::clipboard::{Selection, SelectionKind};

use super::download_dir;

/// Max size of a single inbound file (256 MiB). Guards against a malicious
/// client advertising u64::MAX to exhaust disk/memory.
const MAX_FILE_SIZE: u64 = 256 * 1024 * 1024;
/// Bytes requested per RANGE chunk.
const CHUNK_SIZE: u32 = 4 * 1024 * 1024;
/// How long to wait for one FileContentsResponse.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

type EventSender = std::sync::Arc<OnceLock<mpsc::UnboundedSender<ServerEvent>>>;

/// Global routing table: stream_id -> waiting response channel.
static WAITERS: OnceLock<Mutex<HashMap<u32, oneshot::Sender<FileContentsResponse<'static>>>>> =
    OnceLock::new();

fn waiters() -> &'static Mutex<HashMap<u32, oneshot::Sender<FileContentsResponse<'static>>>> {
    WAITERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Called from the backend's on_file_contents_response (RDP task). Route the
/// owned response to the task waiting on this stream_id.
pub fn on_response(response: &FileContentsResponse<'_>) {
    let owned = response.clone().into_owned();
    let mut map = match waiters().lock() {
        Ok(map) => map,
        Err(err) => {
            tracing::warn!(error = %err, "file download waiter lock poisoned");
            return;
        }
    };
    if let Some(tx) = map.remove(&response.stream_id()) {
        let _ = tx.send(owned);
    } else {
        tracing::debug!(
            stream_id = response.stream_id(),
            "ignoring an unmatched file response"
        );
    }
}

/// Allocate a unique stream id for a new request sequence.
fn next_stream_id() -> u32 {
    static NEXT: OnceLock<Mutex<u32>> = OnceLock::new();
    let mut value = NEXT
        .get_or_init(|| Mutex::new(0x8000_0000))
        .lock()
        .expect("stream id lock poisoned");
    let id = *value;
    *value = value.wrapping_add(1);
    id
}

/// Register a waiter and send one request to the client.
async fn request(
    events: &EventSender,
    request: FileContentsRequest,
) -> Option<FileContentsResponse<'static>> {
    let stream_id = request.stream_id;
    let (tx, rx) = oneshot::channel();
    match waiters().lock() {
        Ok(mut map) => {
            map.insert(stream_id, tx);
        }
        Err(err) => {
            tracing::warn!(error = %err, "file download waiter lock poisoned");
            return None;
        }
    }
    let Some(sender) = events.get().cloned() else {
        let _ = waiters().lock().map(|mut m| m.remove(&stream_id));
        return None;
    };
    if sender
        .send(ServerEvent::Clipboard(
            ClipboardMessage::SendFileContentsRequest(request),
        ))
        .is_err()
    {
        let _ = waiters().lock().map(|mut m| m.remove(&stream_id));
        return None;
    }
    match tokio::time::timeout(RESPONSE_TIMEOUT, rx).await {
        Ok(Ok(response)) => Some(response),
        Ok(Err(_)) => None, // sender dropped
        Err(_) => {
            tracing::warn!(stream_id, "timed out waiting for file contents");
            let _ = waiters().lock().map(|mut m| m.remove(&stream_id));
            None
        }
    }
}

/// Is this response an error?
fn is_error(response: &FileContentsResponse<'_>) -> bool {
    response.is_error()
}

/// Fetch one file by index into its final `target` path (already validated
/// by `files::safe_remote_path`), returning the path on success.
async fn fetch_file(
    events: &EventSender,
    index: i32,
    name: &str,
    target: &Path,
    clip_data_id: Option<u32>,
) -> Option<PathBuf> {
    let stream_id = next_stream_id();

    // SIZE request.
    let size_request = FileContentsRequest {
        stream_id,
        index,
        flags: FileContentsFlags::SIZE,
        position: 0,
        requested_size: 8,
        data_id: clip_data_id,
    };
    let size_response = request(events, size_request).await?;
    if is_error(&size_response) || size_response.data().len() < 8 {
        tracing::warn!(name, "client did not provide a file size");
        return None;
    }
    let size_bytes: [u8; 8] = size_response.data()[..8].try_into().ok()?;
    let size = u64::from_le_bytes(size_bytes);
    if size > MAX_FILE_SIZE {
        tracing::warn!(
            name,
            size,
            "client offered a file larger than the download limit"
        );
        return None;
    }

    // `target` was validated by safe_remote_path in start().
    let path = target;

    // RANGE requests, streaming to disk.
    let file = match std::fs::File::create(path) {
        Ok(file) => file,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "cannot create downloaded file");
            return None;
        }
    };
    let mut file = tokio::fs::File::from_std(file);
    use tokio::io::AsyncWriteExt;
    let mut offset = 0u64;
    while offset < size {
        let want = CHUNK_SIZE.min((size - offset) as u32);
        let range_request = FileContentsRequest {
            stream_id,
            index,
            flags: FileContentsFlags::RANGE,
            position: offset,
            requested_size: want,
            data_id: clip_data_id,
        };
        let response = request(events, range_request).await?;
        if is_error(&response) {
            tracing::warn!(name, offset, "client failed to supply a file range");
            let _ = file.flush().await;
            let _ = tokio::fs::remove_file(&path).await;
            return None;
        }
        let data = response.data();
        if data.is_empty() || data.len() as u64 > want as u64 {
            tracing::warn!(name, offset, "client returned an invalid file chunk");
            let _ = file.flush().await;
            let _ = tokio::fs::remove_file(&path).await;
            return None;
        }
        if file.write_all(data).await.is_err() {
            let _ = tokio::fs::remove_file(&path).await;
            return None;
        }
        offset += data.len() as u64;
    }
    if file.flush().await.is_err() {
        let _ = tokio::fs::remove_file(&path).await;
        return None;
    }
    tracing::info!(name, size, "downloaded clipboard file");
    Some(path.to_path_buf())
}

/// Entry point from on_remote_file_list. Downloads every offered file to a
/// fresh private directory, then publishes a uri-list locally.
pub fn start(
    events: EventSender,
    files: &[FileDescriptor],
    clip_data_id: Option<u32>,
    client: Client,
) {
    if files.is_empty() {
        return;
    }
    let files = files.to_vec();
    let base = download_dir().join(format!("recv-{}", next_stream_id()));

    tokio::spawn(async move {
        if let Err(err) = tokio::fs::create_dir_all(&base).await {
            tracing::warn!(error = %err, "cannot create clipboard download directory");
            return;
        }
        let mut roots: Vec<PathBuf> = Vec::new();
        let is_dir = |d: &FileDescriptor| {
            d.attributes
                .map(|a| a.contains(ironrdp_cliprdr::pdu::ClipboardFileAttributes::DIRECTORY))
                .unwrap_or(false)
        };
        for (i, descriptor) in files.iter().enumerate() {
            // Validate before doing anything: never let a remote path escape
            // the private download root.
            let Some(target) = files::safe_remote_path(
                &base,
                descriptor.relative_path.as_deref(),
                &descriptor.name,
            ) else {
                tracing::warn!(name = %descriptor.name, "rejected an unsafe remote clipboard path");
                continue; // keep the original index for FileContentsRequest
            };
            let is_root = descriptor
                .relative_path
                .as_deref()
                .map(|p| p.is_empty())
                .unwrap_or(true);
            if is_dir(descriptor) {
                if let Err(err) = tokio::fs::create_dir_all(&target).await {
                    tracing::warn!(path = %target.display(), error = %err, "cannot create downloaded directory");
                    continue;
                }
                if is_root {
                    roots.push(target);
                }
                continue;
            }
            if let Some(parent) = target.parent() {
                if let Err(err) = tokio::fs::create_dir_all(parent).await {
                    tracing::warn!(path = %parent.display(), error = %err, "cannot create downloaded file parent");
                    continue;
                }
            }
            if let Some(path) =
                fetch_file(&events, i as i32, &descriptor.name, &target, clip_data_id).await
            {
                if is_root {
                    roots.push(path);
                }
            }
        }
        if roots.is_empty() {
            let _ = tokio::fs::remove_dir_all(&base).await;
            return;
        }
        let uri_data = files::uri_list_from_paths(&roots);
        let gnome_data = files::gnome_copied_files(&roots);
        let mut payloads = HashMap::new();
        payloads.insert(crate::clipboard::mime::URI_LIST.to_string(), uri_data);
        payloads.insert(crate::clipboard::mime::GNOME_COPIED.to_string(), gnome_data);
        let selection = Selection {
            formats: vec![
                crate::clipboard::mime::URI_LIST.to_string(),
                crate::clipboard::mime::GNOME_COPIED.to_string(),
            ],
            kind: SelectionKind::Files(
                roots
                    .iter()
                    .filter_map(|p| {
                        let meta = std::fs::metadata(p).ok()?;
                        Some(crate::clipboard::FileEntry {
                            name: p.file_name()?.to_string_lossy().into_owned(),
                            relative_path: None,
                            path: Some(p.clone()),
                            size: meta.len(),
                            last_write_time: 0,
                            is_directory: meta.is_dir(),
                        })
                    })
                    .collect(),
            ),
            payloads,
        };
        // Publish the uri-list and gnome-copied-files so local apps can paste
        // the downloaded files. The source 'send' callback serves the bytes.
        if !client.publish(selection).await {
            tracing::warn!("the local clipboard refused the downloaded RDP files");
        }
    });
}
