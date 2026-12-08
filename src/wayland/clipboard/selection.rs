//! data-control selection state: offered MIME lists and starting an offer
//! read. The actual pipe reading is driven by the worker's event loop so the
//! Wayland connection keeps dispatching `send` events while data arrives.

use crate::clipboard::{DataRequest, Selection, SelectionKind};
use crate::error::{Error, Result};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
};

/// Cap on a single clipboard transfer.
pub const MAX_TRANSFER_BYTES: usize = 100 * 1024 * 1024;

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
    Ok(manager.get_data_device(seat, qh, ()))
}

/// Ask the compositor to send one MIME of the current selection into a pipe,
/// returning the read fd. The caller (worker loop) must read the fd without
/// blocking the Wayland event queue: the source's `send` event is delivered
/// through that queue, so a synchronous read here would deadlock.
pub fn start_receive(remote: &RemoteSelection, request: &DataRequest) -> Result<(i32, String)> {
    use std::os::fd::{AsFd, FromRawFd};

    let offer = remote.offer.as_ref().ok_or_else(|| Error::Clipboard {
        operation: "read local clipboard data",
        reason: "the clipboard has no current selection".into(),
    })?;
    // For bitmap formats the RDP side asks for PNG. If the local source only
    // offers another image MIME, read that and transcode to PNG after the
    // pipe drain (worker loop).
    let actual_mime = if request.mime_type == crate::clipboard::mime::PNG
        && !remote
            .formats
            .iter()
            .any(|m| m == crate::clipboard::mime::PNG)
    {
        crate::clipboard::mime::IMAGE_MIMES
            .iter()
            .find(|m| remote.formats.iter().any(|f| f == **m))
            .map(|m| (*m).to_string())
    } else {
        remote
            .formats
            .iter()
            .find(|m| ***m == request.mime_type)
            .cloned()
    }
    .ok_or_else(|| Error::Clipboard {
        operation: "read local clipboard data",
        reason: format!("the current selection does not offer {}", request.mime_type),
    })?;

    let mut fds = [0i32; 2];
    // SAFETY: pipe2 with valid pointers; O_CLOEXEC prevents leaking into
    // child processes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(Error::System {
            operation: "create a clipboard transfer pipe",
            detail: std::io::Error::last_os_error().to_string(),
        });
    }
    // SAFETY: fds[1] is a freshly created, owned write end. Passing a
    // borrowed fd makes wayland-client dup it for the wire message.
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    offer.receive(actual_mime.clone(), write_end.as_fd());
    drop(write_end); // close our copy so the reader sees EOF
    Ok((fds[0], actual_mime))
}

/// Build a domain selection snapshot from an offer's MIME list.
pub fn selection_from_formats(formats: Vec<String>) -> Selection {
    use crate::clipboard::mime;
    let kind = if mimes_contain(&formats, &[mime::URI_LIST]) {
        SelectionKind::Files(Vec::new()) // file contents handled in a later phase
    } else if formats
        .iter()
        .any(|m| mime::IMAGE_MIMES.contains(&m.as_str()))
    {
        SelectionKind::Image { png: Vec::new() }
    } else if formats.iter().any(|m| m == mime::HTML) {
        SelectionKind::Html {
            html: String::new(),
        }
    } else if mimes_contain(
        &formats,
        &[mime::TEXT_UTF8, mime::TEXT_PLAIN, mime::UTF8_STRING],
    ) {
        SelectionKind::Text(String::new())
    } else {
        SelectionKind::Empty
    };
    Selection {
        formats,
        kind,
        ..Default::default()
    }
}

fn mimes_contain(formats: &[String], candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|want| formats.iter().any(|m| m == want))
}

#[cfg(test)]
mod tests {
    use super::*;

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
