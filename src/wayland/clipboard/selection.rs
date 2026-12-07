//! data-control selection state: offered MIME lists, reading an offer through
//! a pipe, and publishing a selection via a data source.
//!
//! Some helpers are reachable only in the file-transfer phase.
#![allow(dead_code)]

use std::io::Read;
use std::os::fd::{AsFd, FromRawFd};
use std::time::Duration;

use wayland_client::protocol::wl_seat::WlSeat;
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
};

use crate::clipboard::{DataRequest, DataResponse, Selection, SelectionKind};
use crate::error::{Error, Result};

/// Cap on a single clipboard transfer. Mirrors the upstream native backend;
/// larger selections are rejected with an explicit error rather than
/// allocating unbounded memory.
pub const MAX_TRANSFER_BYTES: usize = 100 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Current remote selection as reported by data-control.
#[derive(Debug, Default)]
pub struct RemoteSelection {
    pub offer: Option<ZwlrDataControlOfferV1>,
    pub formats: Vec<String>,
    /// Monotonic generation so a stale offer can be rejected after the
    /// selection changes (Cutefish sends a fresh offer on every change).
    pub generation: u64,
}

/// Bind the manager and create a data device for the given seat.
pub fn bind_device(
    manager: &ZwlrDataControlManagerV1,
    seat: &WlSeat,
    qh: &wayland_client::QueueHandle<super::worker::State>,
) -> Result<ZwlrDataControlDeviceV1> {
    let device = manager.get_data_device(seat, qh, ());
    Ok(device)
}

/// Read one MIME from an offer. Uses a pipe: the compositor writes the bytes
/// into the write end; we read until EOF. A missing MIME or a stale offer
/// yields an empty read, which the caller turns into an explicit error.
pub fn receive(offer: &ZwlrDataControlOfferV1, mime_type: &str) -> Result<DataResponse> {
    let mut fds = [0i32; 2];
    // SAFETY: pipe2 with valid pointers; O_CLOEXEC prevents leaking into child
    // processes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(Error::System {
            operation: "create a clipboard transfer pipe",
            detail: std::io::Error::last_os_error().to_string(),
        });
    }
    // SAFETY: fds[1] is a freshly created, owned write end.
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    offer.receive(mime_type.to_string(), write_end.as_fd());
    drop(write_end); // close our copy so the reader sees EOF

    // SAFETY: fds[0] is the owned read end; set a deadline so a hung source
    // cannot block the worker forever.
    let mut read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    // Non-blocking read with a deadline via poll.
    let mut data = Vec::new();
    let deadline = std::time::Instant::now() + READ_TIMEOUT;
    loop {
        let mut pollfd = libc::pollfd {
            fd: fds[0],
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pollfd is valid for the call.
        let ready = unsafe { libc::poll(&mut pollfd, 1, READ_TIMEOUT.as_millis() as i32) };
        if ready <= 0 {
            break;
        }
        let mut buf = [0u8; 64 * 1024];
        match read_end.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if data.len() > MAX_TRANSFER_BYTES {
                    return Err(Error::Clipboard {
                        operation: "read local clipboard data",
                        reason: format!("selection exceeds the {MAX_TRANSFER_BYTES} byte limit"),
                    });
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(Error::System {
                    operation: "read the clipboard transfer pipe",
                    detail: err.to_string(),
                })
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Clipboard {
                operation: "read local clipboard data",
                reason: "the clipboard owner did not finish in time".into(),
            });
        }
    }
    Ok(DataResponse { data })
}

/// Choose which local MIME to read for a given domain selection kind.
pub fn mime_for_kind(kind: &SelectionKind) -> &'static str {
    match kind {
        SelectionKind::Text(_) => crate::clipboard::mime::TEXT_UTF8,
        SelectionKind::Image { .. } => crate::clipboard::mime::PNG,
        SelectionKind::Html { .. } => crate::clipboard::mime::HTML,
        SelectionKind::Files(_) => crate::clipboard::mime::URI_LIST,
        SelectionKind::Empty => "",
    }
}

/// Build a domain selection snapshot from an offer's MIME list and the data
/// actually read for it. Only the first available representation is used;
/// the format list still carries all MIME names the source advertised.
pub fn selection_from_formats(formats: Vec<String>) -> Selection {
    use crate::clipboard::mime;
    let kind = if mimes_contain(&formats, &[mime::URI_LIST]) {
        SelectionKind::Files(Vec::new()) // file contents handled in a later phase
    } else if formats.iter().any(|m| m == mime::PNG) {
        SelectionKind::Image { png: Vec::new() }
    } else if mimes_contain(
        &formats,
        &[mime::TEXT_UTF8, mime::TEXT_PLAIN, mime::UTF8_STRING],
    ) {
        SelectionKind::Text(String::new())
    } else {
        SelectionKind::Empty
    };
    Selection { formats, kind }
}

fn mimes_contain(formats: &[String], candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|want| formats.iter().any(|m| m == want))
}

/// Helper used by the worker when handling a `Read` command: check the MIME is
/// still advertised, then read from the offer.
pub fn read_request(remote: &RemoteSelection, request: &DataRequest) -> Result<DataResponse> {
    let offer = remote.offer.as_ref().ok_or_else(|| Error::Clipboard {
        operation: "read local clipboard data",
        reason: "the clipboard has no current selection".into(),
    })?;
    if !remote.formats.iter().any(|m| m == &request.mime_type) {
        return Err(Error::Clipboard {
            operation: "read local clipboard data",
            reason: format!("the current selection does not offer {}", request.mime_type),
        });
    }
    receive(offer, &request.mime_type)
}

/// A published data source: owns the source proxy and the bytes to serve.
#[derive(Debug)]
pub struct PublishedSource {
    pub source: ZwlrDataControlSourceV1,
    pub selection: Selection,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_for_kind_prefers_utf8_text() {
        assert_eq!(
            mime_for_kind(&SelectionKind::Text("x".into())),
            "text/plain;charset=utf-8"
        );
        assert_eq!(
            mime_for_kind(&SelectionKind::Image { png: vec![] }),
            "image/png"
        );
    }

    #[test]
    fn selection_kind_priority_files_first() {
        let selection = selection_from_formats(vec![
            "text/plain;charset=utf-8".into(),
            "text/uri-list".into(),
        ]);
        assert!(matches!(selection.kind, SelectionKind::Files(_)));
    }

    #[test]
    fn unknown_formats_are_empty() {
        let selection = selection_from_formats(vec!["application/x-unknown".into()]);
        assert_eq!(selection.kind, SelectionKind::Empty);
    }
}
