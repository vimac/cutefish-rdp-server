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
        if !decoded.starts_with('/') || decoded.contains('\0') {
            tracing::debug!(path = %decoded, "skipping non-local or malformed file URI");
            continue;
        }
        paths.push(PathBuf::from(decoded));
    }
    Ok(paths)
}

/// Max number of entries in one file copy (matches IronRDP's file-list cap).
const MAX_FILE_COUNT: usize = 100_000;

/// Wire-name length of an entry: `relative_path + '\' + name` in UTF-16 units.
fn wire_name_len(entry: &FileEntry) -> usize {
    match entry.relative_path.as_deref() {
        Some(p) if !p.is_empty() => {
            p.encode_utf16().count() + 1 + entry.name.encode_utf16().count()
        }
        _ => entry.name.encode_utf16().count(),
    }
}

/// An entry is sendable if the wire name fits and is not absolute. Filtering
/// must happen BEFORE building the descriptor list, otherwise shifting indices
/// would break subsequent FileContentsRequest responses.
fn is_sendable(entry: &FileEntry) -> bool {
    let wire = entry
        .relative_path
        .as_deref()
        .filter(|p| !p.is_empty())
        .unwrap_or(&entry.name);
    !entry.name.is_empty() && wire_name_len(entry) <= 259 && !is_absolute_wire(wire)
}

/// Reject Unix/UNC/Windows-drive absolute names and traversal components.
fn is_absolute_wire(wire: &str) -> bool {
    wire.starts_with('/')
        || wire.starts_with('\\')
        || wire.starts_with("\\\\?\\")
        || wire
            .as_bytes()
            .get(1)
            .is_some_and(|&b| b == b':' && wire.as_bytes()[0].is_ascii_alphabetic())
}

/// Recursively collect one root into entries (pre-order: directory itself
/// first, then its children). Symlinks are skipped to avoid cycles and escapes.
fn collect_entry(path: &Path, name: String, relative: Option<String>, out: &mut Vec<FileEntry>) {
    if out.len() >= MAX_FILE_COUNT {
        return;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        tracing::warn!(path = %path.display(), "skipping unavailable clipboard file");
        return;
    };
    if meta.file_type().is_symlink() {
        tracing::debug!(path = %path.display(), "skipping symlink in clipboard file copy");
        return;
    }
    let last_write_time = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| unix_secs_to_filetime(d.as_secs()))
        .unwrap_or(0);
    let entry = FileEntry {
        name: name.clone(),
        relative_path: relative.clone(),
        path: Some(path.to_path_buf()),
        size: if meta.is_dir() { 0 } else { meta.len() },
        last_write_time,
        is_directory: meta.is_dir(),
    };
    if !is_sendable(&entry) {
        // A bad name means every descendant's wire name is also bad.
        tracing::warn!(path = %path.display(), "skipping unrepresentable clipboard file");
        return;
    }
    out.push(entry);
    if !meta.is_dir() {
        return;
    }
    let children_relative = match relative {
        Some(p) => format!("{p}\\{name}"),
        None => name,
    };
    let mut children: Vec<std::fs::DirEntry> = match std::fs::read_dir(path) {
        Ok(rd) => rd.filter_map(|entry| entry.ok()).collect(),
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "cannot list clipboard directory");
            return;
        }
    };
    children.sort_by_key(|e| e.file_name());
    for child in children {
        let child_name = child.file_name().to_string_lossy().into_owned();
        collect_entry(
            &child.path(),
            child_name,
            Some(children_relative.clone()),
            out,
        );
    }
}

/// Stat each path into [`FileEntry`] entries. Directories are expanded into a
/// pre-order tree with wire-form relative paths; files stay at the root.
/// Missing/unreadable paths are skipped with a warning.
pub fn entries_from_paths(paths: &[PathBuf]) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        collect_entry(path, name, None, &mut entries);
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
/// FileGroupDescriptorW list. The wire name is `relative_path\name`; the
/// 259-unit limit applies to the combined string (per MS-RDPECLIP 2.2.5.2.3.1).
pub fn to_rdp_descriptor(entry: &FileEntry) -> Result<RdpFileDescriptor> {
    if !is_sendable(entry) {
        return Err(Error::Clipboard {
            operation: "build an RDP file descriptor",
            reason: format!(
                "file name is empty, absolute, or exceeds 259 UTF-16 units: {}",
                entry.name
            ),
        });
    }
    let mut descriptor =
        RdpFileDescriptor::new(entry.name.clone()).with_last_write_time(entry.last_write_time);
    if let Some(relative) = entry.relative_path.as_deref().filter(|p| !p.is_empty()) {
        descriptor = descriptor.with_relative_path(relative.to_string());
    }
    if entry.is_directory {
        descriptor = descriptor.with_attributes(ClipboardFileAttributes::DIRECTORY);
    } else {
        descriptor = descriptor.with_file_size(entry.size);
    }
    Ok(descriptor)
}

/// Safely join a remote descriptor's `relative_path` + `name` under `base`.
/// Rejects traversal, separators, NUL, and drive letters in every component.
pub fn safe_remote_path(base: &Path, relative: Option<&str>, name: &str) -> Option<PathBuf> {
    fn safe_component(component: &str) -> bool {
        !component.is_empty()
            && component != "."
            && component != ".."
            && !component.contains(['/', '\\', '\0', ':'])
    }
    let mut path = base.to_path_buf();
    if let Some(relative) = relative.filter(|p| !p.is_empty()) {
        for component in relative.split('\\') {
            if !safe_component(component) {
                return None;
            }
            path.push(component);
        }
    }
    if !safe_component(name) {
        return None;
    }
    path.push(name);
    path.starts_with(base).then_some(path)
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
            relative_path: None,
            path: None,
            size: 0,
            last_write_time: 0,
            is_directory: false,
        };
        assert!(to_rdp_descriptor(&entry).is_err());
    }

    #[test]
    fn directory_tree_is_collected_with_relative_paths() {
        let root = std::env::temp_dir().join(format!("cutefish-clip-test-{}", std::process::id()));
        let sub = root.join("sub");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("top.txt"), b"top").unwrap();
        std::fs::write(sub.join("nested.txt"), b"nested").unwrap();
        let entries = entries_from_paths(&[root.clone()]);
        // Pre-order: root dir, then sorted children (sub dir, top.txt, nested).
        assert_eq!(entries.len(), 4);
        assert!(entries[0].is_directory);
        assert_eq!(entries[0].name, root.file_name().unwrap().to_string_lossy());
        assert_eq!(entries[0].relative_path, None);
        let nested = entries.iter().find(|e| e.name == "nested.txt").unwrap();
        let expected_relative = format!("{}\\sub", root.file_name().unwrap().to_string_lossy());
        assert_eq!(
            nested.relative_path.as_deref(),
            Some(expected_relative.as_str())
        );
        let descriptor = to_rdp_descriptor(nested).unwrap();
        assert_eq!(
            descriptor.relative_path.as_deref(),
            nested.relative_path.as_deref()
        );
        assert_eq!(descriptor.file_size, Some(6));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn safe_remote_path_rejects_traversal() {
        let base = Path::new("/tmp/clipboard");
        assert!(safe_remote_path(base, Some("a\\b"), "file.txt").is_some());
        assert!(safe_remote_path(base, Some(".."), "file.txt").is_none());
        assert!(safe_remote_path(base, Some("a\\..\\b"), "file.txt").is_none());
        assert!(safe_remote_path(base, None, "a:b").is_none());
        assert!(safe_remote_path(base, None, "../escape").is_none());
        assert!(safe_remote_path(base, None, "a/b").is_none());
        assert!(safe_remote_path(base, None, "a\\b").is_none());
        assert!(safe_remote_path(base, None, "nul\0byte").is_none());
        assert!(safe_remote_path(base, Some("/absolute"), "x").is_none());
    }

    #[test]
    fn oversized_relative_path_is_rejected() {
        // 300 UTF-16 units in relative path alone exceeds the 259 wire limit.
        let entry = FileEntry {
            name: "x".into(),
            relative_path: Some("a".repeat(300)),
            path: None,
            size: 0,
            last_write_time: 0,
            is_directory: false,
        };
        assert!(to_rdp_descriptor(&entry).is_err());
        // 259 total (128 + 1 + 130) is accepted.
        let entry = FileEntry {
            name: "b".repeat(130),
            relative_path: Some("a".repeat(128)),
            ..entry
        };
        assert!(to_rdp_descriptor(&entry).is_ok());
    }

    #[test]
    fn malicious_uri_lists_never_panic() {
        let cases: [&[u8]; 6] = [
            b"",
            b"\xff\xfe invalid utf8",
            b"file://",          // no path
            b"file:///%",        // truncated escape
            b"file:///%00",      // NUL in path
            b"file:///\xc3\x28", // invalid UTF-8 in escape result
        ];
        for case in cases {
            let _ = parse_uri_list(case); // must not panic
        }
    }
}
