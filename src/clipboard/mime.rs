//! The single source of truth for clipboard format mapping.
//!
//! Linux clipboard offers many aliases for the same content; RDP has a small
//! set of well-defined formats. Every translation goes through this module so
//! there is exactly one place to fix an alias or a priority.
//!
//! Optional formats (HTML, JPEG/GIF/TIFF) and charset helpers are defined now
//! so this table stays the single source of truth as later phases land.
#![allow(dead_code)]

use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, ClipboardFormatName};

/// Local MIME names, kept as constants so a typo fails at compile time.
pub const TEXT_UTF8: &str = "text/plain;charset=utf-8";
pub const TEXT_PLAIN: &str = "text/plain";
pub const UTF8_STRING: &str = "UTF8_STRING";
pub const STRING: &str = "STRING";
pub const TEXT: &str = "TEXT";
pub const HTML: &str = "text/html";
pub const PNG: &str = "image/png";
pub const BMP: &str = "image/bmp";
pub const JPEG: &str = "image/jpeg";
pub const GIF: &str = "image/gif";
pub const TIFF: &str = "image/tiff";
pub const URI_LIST: &str = "text/uri-list";
pub const GNOME_COPIED: &str = "x-special/gnome-copied-files";
/// Cutefish clipboard service marker; internal, never sent over RDP.
pub const CUTEFISH_MARKER: &str = "application/x-cutefish-clipboard";
pub const CUTEFISH_HISTORY: &str = "application/x-cutefish-clipboard-history";
/// Qt image private type; Qt apps also advertise image/png, which we use.
pub const QT_IMAGE: &str = "application/x-qt-image";

/// Text MIME aliases in source-priority order (highest fidelity first).
pub const TEXT_MIMES: &[&str] = &[TEXT_UTF8, TEXT_PLAIN, UTF8_STRING, STRING, TEXT];

/// Image MIME aliases, highest fidelity first. All decode to PNG internally.
pub const IMAGE_MIMES: &[&str] = &[PNG, BMP, TIFF, JPEG, GIF];

pub fn text_mimes() -> Vec<String> {
    TEXT_MIMES.iter().map(|m| (*m).to_string()).collect()
}

/// Whether a MIME type is an internal marker that must not cross RDP.
pub fn is_internal(mime_type: &str) -> bool {
    mime_type == CUTEFISH_MARKER || mime_type == CUTEFISH_HISTORY || mime_type == QT_IMAGE
}

/// Decode a text payload. `STRING` is Latin-1 on Cutefish/X11; every other
/// text MIME is UTF-8. Invalid UTF-8 is an explicit error, never lossy.
pub fn decode_text(mime_type: &str, data: &[u8]) -> Result<String, String> {
    if mime_type == STRING {
        return Ok(data.iter().map(|&b| char::from(b)).collect());
    }
    String::from_utf8(data.to_vec())
        .map_err(|err| format!("clipboard text ({mime_type}) is not valid UTF-8: {err}"))
}

/// Find the first offered MIME that matches a preferred local MIME.
/// Handles the `text/plain` vs `text/plain;charset=utf-8` parameter
/// difference that is ubiquitous in the Linux clipboard ecosystem.
pub fn find_mime_match<'a>(offered: &'a [String], preferred: &[&str]) -> Option<&'a str> {
    for want in preferred {
        for candidate in offered {
            if candidate == want {
                return Some(candidate);
            }
        }
        // Parameter-insensitive match: "text/plain;charset=utf-8" satisfies
        // "text/plain" and vice versa, but only for the text family.
        if *want == TEXT_PLAIN || *want == TEXT_UTF8 {
            for candidate in offered {
                if mime_family(candidate) == Some(TEXT_PLAIN) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Strip MIME parameters (`text/plain;charset=utf-8` -> `text/plain`).
fn mime_family(mime_type: &str) -> Option<&str> {
    mime_type
        .split(';')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// RDP formats advertised for a local selection, in priority order.
/// File selections use reserved ids so the RDP side can route them to the
/// right handler; the well-known CF_* ids are used for single-representation
/// data.
pub fn rdp_formats_for(formats: &[String]) -> Vec<ClipboardFormat> {
    let mut result = Vec::new();
    let has = |name: &str| formats.iter().any(|m| m == name);
    let has_family = |family: &str| formats.iter().any(|m| mime_family(m) == Some(family));

    let has_files = formats.iter().any(|m| m == URI_LIST || m == GNOME_COPIED);
    if has_files {
        // IronRDP's file state machine recognises FileGroupDescriptorW by
        // name; the preferred drop effect makes Windows Explorer use its
        // native copy machinery on paste.
        result.push(
            ClipboardFormat::new(FILE_DESCRIPTOR_ID).with_name(ClipboardFormatName::FILE_LIST),
        );
        result.push(
            ClipboardFormat::new(DROP_EFFECT_ID)
                .with_name(ClipboardFormatName::PREFERRED_DROP_EFFECT),
        );
        return result;
    }
    {
        if has_family(TEXT_PLAIN) || has(UTF8_STRING) || has(STRING) || has(TEXT) {
            result.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
        }
        if has(HTML) {
            result.push(ClipboardFormat::new(HTML_ID).with_name(ClipboardFormatName::HTML));
        }
        if IMAGE_MIMES.iter().any(|m| has(m)) {
            result.push(ClipboardFormat::new(ClipboardFormatId::CF_DIBV5));
            result.push(ClipboardFormat::new(ClipboardFormatId::CF_DIB));
        }
    }
    result
}

// Reserved ids for registered formats that have no well-known CF_ constant.
// Windows RDP uses the format *name* for these; the id only has to be unique
// within a FormatList and stable for this server.
pub const FILE_DESCRIPTOR_ID: ClipboardFormatId = ClipboardFormatId(0xC0FE);
pub const DROP_EFFECT_ID: ClipboardFormatId = ClipboardFormatId(0xC0FD);
pub const HTML_ID: ClipboardFormatId = ClipboardFormatId(0xC0FC);

/// Map an incoming RDP format to the local MIME we need to produce/read.
/// Returns `None` for formats the adapter deliberately ignores.
pub fn local_mime_for(format: &ClipboardFormat) -> Option<&'static str> {
    if format.name.as_ref().map(|n| n.value()) == Some(ClipboardFormatName::FILE_LIST.value()) {
        return Some(URI_LIST);
    }
    if format.name.as_ref().map(|n| n.value()) == Some(ClipboardFormatName::HTML.value()) {
        return Some(HTML);
    }
    match format.id {
        ClipboardFormatId::CF_UNICODETEXT => Some(TEXT_UTF8),
        ClipboardFormatId::CF_TEXT => Some(TEXT_UTF8),
        ClipboardFormatId::CF_DIB | ClipboardFormatId::CF_DIBV5 => Some(PNG),
        // FormatDataRequest carries only an id, not a name.
        HTML_ID => Some(HTML),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn text_mimes_are_in_priority_order() {
        assert_eq!(TEXT_MIMES[0], TEXT_UTF8);
        assert_eq!(text_mimes().len(), 5);
    }

    #[test]
    fn internal_markers_are_filtered() {
        assert!(is_internal(CUTEFISH_MARKER));
        assert!(is_internal(QT_IMAGE));
        assert!(!is_internal(TEXT_UTF8));
    }

    #[test]
    fn string_is_decoded_as_latin1() {
        assert_eq!(decode_text(STRING, &[0xE9]).unwrap(), "é");
    }

    #[test]
    fn invalid_utf8_is_an_error() {
        assert!(decode_text(TEXT_UTF8, &[0xFF]).is_err());
    }

    #[test]
    fn mime_match_ignores_charset_parameter() {
        let offered = fmt(&[TEXT_UTF8]);
        assert_eq!(find_mime_match(&offered, &[TEXT_PLAIN]), Some(TEXT_UTF8));
    }

    #[test]
    fn text_selection_maps_to_unicode_only() {
        let formats = rdp_formats_for(&fmt(&[TEXT_UTF8, TEXT_PLAIN, UTF8_STRING]));
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].id, ClipboardFormatId::CF_UNICODETEXT);
    }

    #[test]
    fn png_selection_maps_to_dib() {
        let formats = rdp_formats_for(&fmt(&[PNG]));
        assert!(formats.iter().any(|f| f.id == ClipboardFormatId::CF_DIBV5));
    }

    #[test]
    fn file_selection_maps_to_file_descriptor() {
        let formats = rdp_formats_for(&fmt(&[URI_LIST, CUTEFISH_MARKER]));
        assert_eq!(formats.len(), 2);
        assert_eq!(formats[0].id, FILE_DESCRIPTOR_ID);
        assert_eq!(formats[1].id, DROP_EFFECT_ID);
    }

    #[test]
    fn incoming_formats_map_to_local_mimes() {
        assert_eq!(
            local_mime_for(&ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)),
            Some(TEXT_UTF8)
        );
        assert_eq!(
            local_mime_for(&ClipboardFormat::new(FILE_DESCRIPTOR_ID)),
            None
        );
    }
}
