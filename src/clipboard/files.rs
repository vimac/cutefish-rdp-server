//! File-clipboard interop: `text/uri-list` <-> domain [`FileEntry`].
//!
//! Linux file copies advertise `text/uri-list` (CRLF-separated, percent-encoded
//! `file://` URLs). RDP uses `FileGroupDescriptorW` + `FileContentsRequest`.
//! All URI parsing/encoding lives here so it stays consistent across phases.

use std::path::{Path, PathBuf};

use ironrdp_cliprdr::pdu::{ClipboardFileAttributes, FileDescriptor as RdpFileDescriptor};

use super::FileEntry;
use crate::error::{Error, Result};

/// Windows FILETIME epoch offset (1601-01-01 to 1970-01-01, in 100ns ticks).
const FILETIME_UNIX_OFFSET: u64 = 116_444_736_000_000_000;

/// Convert Unix seconds to Windows FILETIME.
pub fn unix_secs_to_filetime(secs: u64) -> u64 {
    secs.saturating_mul(10_000_000)
        .saturating_add(FILETIME_UNIX_OFFSET)
}

/// Percent-decode a URI component. Returns an error on malformed escapes so a
/// corrupt clipboard never produces a silently wrong path.
fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(Error::Clipboard {
                        operation: "decode a clipboard file URI",
                        reason: "truncated percent escape".into(),
                    });
                }
                let hex = &input[i + 1..i + 3];
                let value = u8::from_str_radix(hex, 16).map_err(|_| Error::Clipboard {
                    operation: "decode a clipboard file URI",
                    reason: format!("invalid percent escape %{hex}"),
                })?;
                out.push(value);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|err| Error::Clipboard {
        operation: "decode a clipboard file URI",
        reason: format!("URI is not valid UTF-8: {err}"),
    })
}

/// Parse `text/uri-list` bytes into absolute local paths. Lines starting with
/// `#` are comments; empty lines are ignored. Non-`file://` URIs are skipped
/// with a debug log (e.g. a web link copied alongside files).
pub fn parse_uri_list(data: &[u8]) -> Result<Vec<PathBuf>> {
    let text = String::from_utf8(data.to_vec()).map_err(|err| Error::Clipboard {
        operation: "parse text/uri-list",
        reason: format!("uri-list is not valid UTF-8: {err}"),
    })?;
    let mut paths = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(encoded) = line.strip_prefix("file://") else {
            tracing::debug!(uri = line, "skipping non-file URI in clipboard");
            continue;
        };
        let decoded = percent_decode(encoded)?;
        // file:///path/to/x -> the decoded string is "/path/to/x" (the third
        // slash is the leading '/' of the absolute path). On some producers
        // file://host/path appears; only local (empty/host=localhost) is valid.
        if !decoded.starts_with('/') {
            tracing::debug!(path = %decoded, "skipping non-local file URI");
            continue;
        }
        paths.push(PathBuf::from(decoded));
    }
    Ok(paths)
}

/// Stat each path into a [`FileEntry`]. Missing/unreadable files are skipped
/// with a warning (a file may be deleted between copy and paste).
pub fn entries_from_paths(paths: &[PathBuf]) -> Vec<FileEntry> {
    let mut entries = Vec::with_capacity(paths.len());
    for path in paths {
        match std::fs::metadata(path) {
            Ok(meta) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                let last_write_time = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| unix_secs_to_filetime(d.as_secs()))
                    .unwrap_or(0);
                entries.push(FileEntry {
                    name,
                    path: Some(path.clone()),
                    size: meta.len(),
                    last_write_time,
                    is_directory: meta.is_dir(),
                });
            }
            Err(err) => {
                tracing::warn!(path = %path.display(), error = %err, "skipping unavailable clipboard file");
            }
        }
    }
    entries
}

/// Percent-encode a local path into a `file://` URI for `text/uri-list`.
fn uri_from_path(path: &Path) -> String {
    let mut out = String::from("file://");
    for &b in path.to_string_lossy().as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build `text/uri-list` bytes (CRLF-separated) from local file paths.
pub fn uri_list_from_paths(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for path in paths {
        out.push_str(&uri_from_path(path));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// Build `x-special/gnome-copied-files` bytes (a `copy\n` prefix followed by
/// the same URIs) so Nautilus and other GTK file managers recognise the paste.
pub fn gnome_copied_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::from("copy\n");
    for path in paths {
        out.push_str(&uri_from_path(path));
        out.push('\n');
    }
    out.into_bytes()
}

/// Convert a local [`FileEntry`] into an RDP `FileDescriptor` for the
/// FileGroupDescriptorW list. Names are basenames only (no source paths).
pub fn to_rdp_descriptor(entry: &FileEntry) -> Result<RdpFileDescriptor> {
    let name_len = entry.name.encode_utf16().count();
    if name_len == 0 || name_len >= 260 {
        return Err(Error::Clipboard {
            operation: "build an RDP file descriptor",
            reason: format!(
                "file name is empty or exceeds 259 characters: {}",
                entry.name
            ),
        });
    }
    let mut descriptor = RdpFileDescriptor::new(entry.name.clone())
        .with_file_size(entry.size)
        .with_last_write_time(entry.last_write_time);
    if entry.is_directory {
        descriptor = descriptor.with_attributes(ClipboardFileAttributes::DIRECTORY);
    }
    Ok(descriptor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_decodes_uri_list() {
        let data = b"# comment\r\nfile:///home/mac/a%20b.txt\r\nfile:///tmp/c.txt\r\n";
        let paths = parse_uri_list(data).unwrap();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/home/mac/a b.txt"),
                PathBuf::from("/tmp/c.txt"),
            ]
        );
    }

    #[test]
    fn skips_non_file_uris() {
        let paths = parse_uri_list(b"https://example.com/x\r\nfile:///tmp/x\r\n").unwrap();
        assert_eq!(paths, vec![PathBuf::from("/tmp/x")]);
    }

    #[test]
    fn rejects_malformed_percent_escape() {
        assert!(parse_uri_list(b"file:///tmp/%ZZ").is_err());
    }

    #[test]
    fn uri_list_roundtrip() {
        let paths = vec![
            PathBuf::from("/home/mac/a b.txt"),
            PathBuf::from("/tmp/c.txt"),
        ];
        let encoded = uri_list_from_paths(&paths);
        assert_eq!(parse_uri_list(&encoded).unwrap(), paths);
    }

    #[test]
    fn filetime_epoch_offset() {
        assert_eq!(unix_secs_to_filetime(0), FILETIME_UNIX_OFFSET);
    }

    #[test]
    fn descriptor_rejects_long_name() {
        let long = "a".repeat(260);
        let entry = FileEntry {
            name: long,
            path: None,
            size: 0,
            last_write_time: 0,
            is_directory: false,
        };
        assert!(to_rdp_descriptor(&entry).is_err());
    }
}
