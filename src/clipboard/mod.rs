//! Clipboard domain: types shared between the CLIPRDR backend (RDP side) and
//! the data-control client (Wayland side).
//!
//! No Wayland proxies and no IronRDP session types live here. Both sides talk
//! in these owned domain values over the bridge, so each side owns its own
//! event loop and neither blocks the other.
//!
//! The full domain vocabulary (HTML, image helpers, MIME predicates) is
//! defined up front; some items only become reachable in later phases.
#![allow(dead_code)]

pub mod adapter;
pub mod bridge;
pub mod files;
pub mod mime;

use std::path::PathBuf;

/// One item from a file-selection clipboard (`text/uri-list`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Basename, never a path (RDP FILEDESCRIPTORW.cFileName).
    pub name: String,
    /// Directory portion relative to the copy root, wire form (`\` separator).
    /// `None` means a root-level item. Never contains an absolute path.
    pub relative_path: Option<String>,
    /// Absolute local path when the source is local; `None` for files offered
    /// by an RDP client that have not been downloaded yet.
    pub path: Option<PathBuf>,
    pub size: u64,
    /// Unix mtime in FILETIME-compatible units when known.
    pub last_write_time: u64,
    pub is_directory: bool,
}

use std::collections::HashMap;

/// A selection snapshot. A single copy can carry several representations;
/// `formats` lists every MIME type the source advertised, in source order.
/// `payloads` holds pre-serialized bytes for MIMEs whose data cannot be
/// derived from `kind` (e.g. downloaded files served as text/uri-list).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub formats: Vec<String>,
    pub kind: SelectionKind,
    pub payloads: HashMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SelectionKind {
    #[default]
    Empty,
    Text(String),
    /// PNG bytes (the native interchange format on the local side).
    Image {
        png: Vec<u8>,
    },
    Html {
        html: String,
    },
    Files(Vec<FileEntry>),
}

impl Selection {
    /// Build a text selection with the canonical MIME set.
    pub fn text(value: impl Into<String>) -> Self {
        Self {
            formats: mime::text_mimes(),
            kind: SelectionKind::Text(value.into()),
            payloads: HashMap::new(),
        }
    }

    /// Build a PNG image selection.
    pub fn image(png: Vec<u8>) -> Self {
        Self {
            formats: vec![mime::PNG.to_string()],
            kind: SelectionKind::Image { png },
            payloads: HashMap::new(),
        }
    }

    pub fn has(&self, mime_type: &str) -> bool {
        self.formats.iter().any(|m| m == mime_type)
    }

    pub fn is_empty(&self) -> bool {
        matches!(self.kind, SelectionKind::Empty) || self.formats.is_empty()
    }
}

/// A request from the RDP side for one representation of the current local
/// selection. `mime_type` is a *local* MIME name chosen by the adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRequest {
    pub mime_type: String,
}

/// Response to [`DataRequest`]; `None` means the selection changed before the
/// data could be read and the caller must re-request with a fresh selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataResponse {
    pub data: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_selection_advertises_canonical_mimes() {
        let selection = Selection::text("hello");
        assert!(selection.has(mime::TEXT_UTF8));
        assert!(selection.has(mime::UTF8_STRING));
        assert_eq!(selection.kind, SelectionKind::Text("hello".into()));
    }

    #[test]
    fn empty_selection_is_detected() {
        assert!(Selection::default().is_empty());
        assert!(!Selection::text("x").is_empty());
    }
}
