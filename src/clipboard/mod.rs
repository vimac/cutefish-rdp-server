//! Clipboard domain: types shared between the CLIPRDR backend (RDP side) and
//! the data-control client (Wayland side).
//!
//! No Wayland proxies and no IronRDP session types live here. Both sides talk
//! in these owned domain values over the bridge, so each side owns its own
//! event loop and neither blocks the other.

pub mod adapter;
pub mod bridge;
pub mod files;
pub mod mime;

use std::path::PathBuf;

/// One local file offered to the RDP client after a local file copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Basename, never a path (RDP FILEDESCRIPTORW.cFileName).
    pub name: String,
    /// Directory portion relative to the copy root, wire form (`\` separator).
    /// `None` means a root-level item. Never contains an absolute path.
    pub relative_path: Option<String>,
    /// Absolute local path.
    pub path: PathBuf,
    pub size: u64,
    /// Unix mtime in FILETIME-compatible units when known.
    pub last_write_time: u64,
    pub is_directory: bool,
}

/// Content copied on the RDP client, on its way to the local clipboard.
///
/// A copy can carry several representations: plain text and HTML travel
/// together so that both terminals and word processors can paste it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// Plain text and/or an HTML fragment; at least one is present.
    RichText {
        text: Option<String>,
        html: Option<String>,
    },
    /// PNG bytes (the interchange format on the local side).
    Image { png: Vec<u8> },
    /// Roots of a file selection, in the order the client listed them.
    Files { roots: Vec<PathBuf> },
}

impl Content {
    /// Every MIME type this content can serve, best representation first.
    pub fn mimes(&self) -> Vec<String> {
        match self {
            Self::RichText { text, html } => {
                let mut mimes = if text.is_some() {
                    mime::text_mimes()
                } else {
                    Vec::new()
                };
                if html.is_some() {
                    mimes.push(mime::HTML.to_string());
                }
                mimes
            }
            Self::Image { .. } => vec![mime::PNG.to_string()],
            Self::Files { .. } => mime::file_mimes(),
        }
    }

    /// The bytes served for one of [`Self::mimes`]; `None` for any other MIME type.
    ///
    /// Every text alias gets the same UTF-8 bytes, like the compositor's own
    /// stored selections: apps pick the alias they understand, not the charset.
    pub fn data_for(&self, mime_type: &str) -> Option<Vec<u8>> {
        match self {
            Self::RichText { text, html } => {
                if mime::is_text(mime_type) {
                    return text.as_ref().map(|text| text.as_bytes().to_vec());
                }
                if mime::is_html(mime_type) {
                    return html.as_ref().map(|html| html.as_bytes().to_vec());
                }
                None
            }
            Self::Image { png } if mime_type == mime::PNG => Some(png.clone()),
            Self::Files { roots } => files::file_selection(mime_type, roots),
            _ => None,
        }
    }
}

/// Bytes read from the local clipboard, tagged with the MIME type they were
/// actually read as, which may be an alias of the one the RDP side asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadData {
    pub mime_type: String,
    pub data: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rich(text: Option<&str>, html: Option<&str>) -> Content {
        Content::RichText {
            text: text.map(str::to_string),
            html: html.map(str::to_string),
        }
    }

    #[test]
    fn rich_text_serves_every_text_alias_and_html() {
        let content = rich(Some("hi"), Some("<b>hi</b>"));
        assert_eq!(content.mimes().len(), mime::TEXT_MIMES.len() + 1);
        for alias in mime::TEXT_MIMES {
            assert_eq!(content.data_for(alias), Some(b"hi".to_vec()));
        }
        assert_eq!(content.data_for(mime::HTML), Some(b"<b>hi</b>".to_vec()));
        assert_eq!(content.data_for(mime::PNG), None);
    }

    #[test]
    fn html_only_content_offers_no_text_alias() {
        let content = rich(None, Some("<b>x</b>"));
        assert_eq!(content.mimes(), vec![mime::HTML.to_string()]);
        assert_eq!(content.data_for(mime::TEXT_UTF8), None);
    }

    #[test]
    fn content_without_representation_advertises_nothing() {
        assert!(rich(None, None).mimes().is_empty());
    }

    #[test]
    fn files_are_served_as_uri_list_and_gnome_copied_files() {
        let content = Content::Files {
            roots: vec![PathBuf::from("/tmp/a b.txt")],
        };
        assert_eq!(content.mimes().len(), 2);
        assert_eq!(
            content.data_for(mime::URI_LIST).unwrap(),
            b"file:///tmp/a%20b.txt\r\n".to_vec()
        );
        assert_eq!(
            content.data_for(mime::GNOME_COPIED).unwrap(),
            b"copy\nfile:///tmp/a%20b.txt\n".to_vec()
        );
        assert_eq!(content.data_for(mime::TEXT_UTF8), None);
    }
}
