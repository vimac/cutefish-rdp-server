//! File-clipboard interop: `text/uri-list` <-> domain [`FileEntry`], and the
//! wire names of RDP file descriptors.
//!
//! Linux file copies advertise `text/uri-list` (CRLF-separated, percent-encoded
//! `file://` URLs). RDP uses `FileGroupDescriptorW` + `FileContentsRequest`.
//! All URI parsing/encoding and every path rule live here so they stay
//! consistent across modules.

use std::path::{Path, PathBuf};

use ironrdp_cliprdr::pdu::{ClipboardFileAttributes, FileDescriptor as RdpFileDescriptor};

use super::mime::{GNOME_COPIED, URI_LIST};
use super::FileEntry;
use crate::error::{Error, Result};

/// Windows FILETIME epoch offset (1601-01-01 to 1970-01-01, in 100ns ticks).
const FILETIME_UNIX_OFFSET: u64 = 116_444_736_000_000_000;

/// Convert Unix seconds to Windows FILETIME.
fn unix_secs_to_filetime(secs: u64) -> u64 {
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
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|err| Error::Clipboard {
        operation: "decode a clipboard file URI",
        reason: format!("URI is not valid UTF-8: {err}"),
    })
}

/// The local paths of a file selection read from the clipboard as
/// `mime_type`: a `text/uri-list`, or the `x-special/gnome-copied-files` of GTK
/// file managers, whose first line names the operation instead of a file. The
/// operation is not interpreted: a cut reaches the RDP side as a copy anyway.
pub fn parse_file_selection(mime_type: &str, data: &[u8]) -> Result<Vec<PathBuf>> {
    let list = if mime_type == GNOME_COPIED {
        match data.iter().position(|&byte| byte == b'\n') {
            Some(end) => &data[end + 1..],
            None => &[],
        }
    } else {
        data
    };
    parse_uri_list(list)
}

/// `text/uri-list` lines: those starting with `#` are comments, empty ones are
/// ignored, and non-`file://` URIs are skipped with a debug log (e.g. a web
/// link copied alongside files).
fn parse_uri_list(data: &[u8]) -> Result<Vec<PathBuf>> {
    let text = String::from_utf8(data.to_vec()).map_err(|err| Error::Clipboard {
        operation: "parse a clipboard file selection",
        reason: format!("the file list is not valid UTF-8: {err}"),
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
/// Longest wire name RDP accepts, in UTF-16 units ([MS-RDPECLIP] 2.2.5.2.3.1).
const MAX_WIRE_NAME_LEN: usize = 259;

/// Wire-name length of an entry: `relative_path + '\' + name` in UTF-16 units.
fn wire_name_len(entry: &FileEntry) -> usize {
    match entry.relative_path.as_deref() {
        Some(path) if !path.is_empty() => {
            path.encode_utf16().count() + 1 + entry.name.encode_utf16().count()
        }
        _ => entry.name.encode_utf16().count(),
    }
}

/// Whether `component` can be one name of a wire path, in either direction: a
/// remote one is joined into the download directory, a local one is sent as
/// it is. Separators, NUL and the drive/steam colon of Windows have no place
/// in a name.
fn is_wire_component(component: &str) -> bool {
    !component.is_empty()
        && component != "."
        && component != ".."
        && !component.contains(['/', '\\', '\0', ':'])
}

/// Whether a `\`-separated wire path is made of names only.
fn is_wire_path(path: &str) -> bool {
    !path.is_empty() && path.split('\\').all(is_wire_component)
}

/// Whether an entry can be named on the wire. This is the only check of its
/// kind: [`entries_from_paths`] drops everything it rejects, so a descriptor
/// list built from its result keeps the indexes of the file cache behind it.
fn is_sendable(entry: &FileEntry) -> bool {
    is_wire_component(&entry.name)
        && entry
            .relative_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .is_none_or(is_wire_path)
        && wire_name_len(entry) <= MAX_WIRE_NAME_LEN
}

/// Recursively collect one root into entries (pre-order: directory itself
/// first, then its children). Symlinks are skipped to avoid cycles and escapes;
/// sockets, FIFOs and devices cannot be read as files.
fn collect_entry(path: &Path, name: String, relative: Option<String>, out: &mut Vec<FileEntry>) {
    if out.len() >= MAX_FILE_COUNT {
        return;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        tracing::warn!(path = %path.display(), "skipping unavailable clipboard file");
        return;
    };
    if !meta.is_dir() && !meta.is_file() {
        tracing::debug!(path = %path.display(), "skipping a symlink or special file in the clipboard file copy");
        return;
    }
    let entry = FileEntry {
        name: name.clone(),
        relative_path: relative.clone(),
        path: path.to_path_buf(),
        size: if meta.is_dir() { 0 } else { meta.len() },
        last_write_time: meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| unix_secs_to_filetime(age.as_secs()))
            .unwrap_or(0),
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
        Some(path) => format!("{path}\\{name}"),
        None => name,
    };
    let mut children: Vec<std::fs::DirEntry> = match std::fs::read_dir(path) {
        Ok(read_dir) => read_dir.filter_map(|entry| entry.ok()).collect(),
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
///
/// Blocking: walks the whole tree, so run it on a blocking task.
pub fn entries_from_paths(paths: &[PathBuf]) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    for path in paths {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        collect_entry(path, name, None, &mut entries);
    }
    entries
}

/// Percent-encode a local path into a `file://` URI for `text/uri-list`.
fn uri_from_path(path: &Path) -> String {
    let mut out = String::from("file://");
    for &byte in path.to_string_lossy().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The bytes of a local file selection for `mime_type`, one of
/// [`mime::FILE_MIMES`]; `None` for any other type.
pub fn file_selection(mime_type: &str, paths: &[PathBuf]) -> Option<Vec<u8>> {
    match mime_type {
        URI_LIST => Some(uri_list_from_paths(paths)),
        GNOME_COPIED => Some(gnome_copied_files(paths)),
        _ => None,
    }
}

/// Build `text/uri-list` bytes (CRLF-separated) from local file paths.
fn uri_list_from_paths(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for path in paths {
        out.push_str(&uri_from_path(path));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// Build `x-special/gnome-copied-files` bytes (a `copy\n` prefix followed by
/// the same URIs) so GTK file managers recognise the paste as a copy.
fn gnome_copied_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::from("copy\n");
    for path in paths {
        out.push_str(&uri_from_path(path));
        out.push('\n');
    }
    out.into_bytes()
}

/// Convert a local [`FileEntry`] into an RDP `FileDescriptor` for the
/// FileGroupDescriptorW list. The wire name is `relative_path\name`. Entries
/// come from [`entries_from_paths`], which only yields sendable ones.
pub fn to_rdp_descriptor(entry: &FileEntry) -> RdpFileDescriptor {
    let mut descriptor =
        RdpFileDescriptor::new(entry.name.clone()).with_last_write_time(entry.last_write_time);
    if let Some(relative) = entry
        .relative_path
        .as_deref()
        .filter(|path| !path.is_empty())
    {
        descriptor = descriptor.with_relative_path(relative.to_string());
    }
    if entry.is_directory {
        descriptor = descriptor.with_attributes(ClipboardFileAttributes::DIRECTORY);
    } else {
        descriptor = descriptor.with_file_size(entry.size);
    }
    descriptor
}

/// Safely join a remote descriptor's `relative_path` + `name` under `base`.
/// Every component has to be a plain name ([`is_wire_component`]), which rules
/// out traversal, separators, NUL, and drive letters.
pub fn safe_remote_path(base: &Path, relative: Option<&str>, name: &str) -> Option<PathBuf> {
    // A missing relative path is a root-level entry, not an unsafe one.
    let relative = relative.unwrap_or("");
    if (!relative.is_empty() && !is_wire_path(relative)) || !is_wire_component(name) {
        return None;
    }
    let mut path = base.to_path_buf();
    for component in relative
        .split('\\')
        .filter(|component| !component.is_empty())
    {
        path.push(component);
    }
    path.push(name);
    path.starts_with(base).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::mime;

    fn entry(name: &str, relative_path: Option<&str>) -> FileEntry {
        FileEntry {
            name: name.into(),
            relative_path: relative_path.map(str::to_string),
            path: PathBuf::from("/tmp/clipboard").join(name),
            size: 0,
            last_write_time: 0,
            is_directory: false,
        }
    }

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
    fn file_selection_roundtrips_in_both_variants() {
        let paths = vec![
            PathBuf::from("/home/mac/a b.txt"),
            PathBuf::from("/tmp/c.txt"),
            PathBuf::from("/home/mac/图片"),
        ];
        for mime_type in mime::FILE_MIMES {
            let encoded = file_selection(mime_type, &paths).unwrap();
            assert_eq!(
                parse_file_selection(mime_type, &encoded).unwrap(),
                paths,
                "{mime_type}"
            );
        }
        assert_eq!(file_selection(mime::TEXT_UTF8, &paths), None);
    }

    #[test]
    fn a_copied_files_list_names_its_operation_first() {
        let encoded =
            file_selection(GNOME_COPIED, std::slice::from_ref(&PathBuf::from("/tmp/x"))).unwrap();
        assert!(encoded.starts_with(b"copy\n"));
        assert_eq!(
            parse_file_selection(GNOME_COPIED, b"cut\nfile:///tmp/y\n").unwrap(),
            vec![PathBuf::from("/tmp/y")]
        );
        // The operation alone names no file.
        assert!(parse_file_selection(GNOME_COPIED, b"copy")
            .unwrap()
            .is_empty());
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

    #[test]
    fn descriptor_carries_the_wire_name_size_and_kind() {
        let nested = FileEntry {
            relative_path: Some("dir\\sub".into()),
            size: 6,
            ..entry("nested.txt", None)
        };
        let descriptor = to_rdp_descriptor(&nested);
        assert_eq!(descriptor.name, "nested.txt");
        assert_eq!(descriptor.relative_path.as_deref(), Some("dir\\sub"));
        assert_eq!(descriptor.file_size, Some(6));
        assert!(descriptor.attributes.is_none());

        let directory = FileEntry {
            is_directory: true,
            ..entry("dir", None)
        };
        let descriptor = to_rdp_descriptor(&directory);
        assert_eq!(
            descriptor.attributes,
            Some(ClipboardFileAttributes::DIRECTORY)
        );
        assert_eq!(descriptor.file_size, None);
    }

    #[test]
    fn sendable_is_the_single_wire_name_rule() {
        assert!(is_sendable(&entry("x", None)));
        assert!(!is_sendable(&entry("", None)));
        assert!(!is_sendable(&entry(&"a".repeat(260), None)));
        // 259 UTF-16 units in total (128 + 1 + 130) fit on the wire, one more does not.
        assert!(is_sendable(&entry(
            &"b".repeat(130),
            Some(&"a".repeat(128))
        )));
        assert!(!is_sendable(&entry(
            &"b".repeat(131),
            Some(&"a".repeat(128))
        )));
        // A non-BMP name counts two units per character.
        assert!(!is_sendable(&entry(&"😀".repeat(130), None)));
        assert!(!is_sendable(&entry("x", Some(&"a".repeat(300)))));
        assert!(is_sendable(&entry("x", Some("a\\b"))));
        // Names come from real files, but a real name may still hold a colon
        // or a backslash: a drive, a stream or a separator on the wire.
        for (name, relative) in [
            ("C:drive", None),
            ("/absolute", None),
            ("\\\\server\\share", None),
            ("a\\b", None),
            ("x", Some("/absolute")),
            ("x", Some("C:\\")),
            ("x", Some("a\\..\\b")),
            ("x", Some("a:b")),
        ] {
            assert!(
                !is_sendable(&entry(name, relative)),
                "{name:?} {relative:?}"
            );
        }
    }

    #[test]
    fn directory_tree_is_collected_with_relative_paths() {
        let root = std::env::temp_dir().join(format!("cutefish-clip-test-{}", std::process::id()));
        let sub = root.join("sub");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("top.txt"), b"top").unwrap();
        std::fs::write(sub.join("nested.txt"), b"nested").unwrap();
        std::fs::create_dir_all(sub.join("empty")).unwrap();

        // Not files: a symlink to a file, one to a directory, and a FIFO.
        std::os::unix::fs::symlink(root.join("top.txt"), root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(&sub, root.join("link-dir")).unwrap();
        let fifo = sub.join("pipe");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the path is a valid NUL-terminated C string and the call
        // only creates a named pipe.
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o644) }, 0);

        let entries = entries_from_paths(std::slice::from_ref(&root));
        let root_name = root.file_name().unwrap().to_string_lossy().into_owned();
        let sub_relative = format!("{root_name}\\sub");
        let listed: Vec<(Option<String>, String)> = entries
            .iter()
            .map(|entry| (entry.relative_path.clone(), entry.name.clone()))
            .collect();
        // Pre-order with children sorted: the root, then `sub` with its
        // children, then `top.txt`. Links and the FIFO are left out.
        assert_eq!(
            listed,
            vec![
                (None, root_name.clone()),
                (Some(root_name.clone()), "sub".into()),
                (Some(sub_relative.clone()), "empty".into()),
                (Some(sub_relative), "nested.txt".into()),
                (Some(root_name), "top.txt".into()),
            ]
        );
        assert!(entries[0].is_directory);
        let nested = entries
            .iter()
            .find(|entry| entry.name == "nested.txt")
            .unwrap();
        assert_eq!(to_rdp_descriptor(nested).file_size, Some(6));
        assert_eq!(nested.path, sub.join("nested.txt"));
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
}
