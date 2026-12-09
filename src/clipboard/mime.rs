//! The single source of truth for clipboard format mapping.
//!
//! Linux clipboard offers many aliases for the same content; RDP has a small
//! set of well-defined formats. Every translation goes through this module so
//! there is exactly one place to fix an alias or a priority: deciding what to
//! advertise ([`advertisement_for`]) and deciding what to read for an
//! advertised format ([`resolve_local`]) share the same predicates.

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
/// Marker of a selection that cutefish-services leaves alone. The service reads
/// and republishes every other selection; one carrying this MIME type with the
/// payload `1` is skipped, so remote clipboard content is not echoed back as a
/// seemingly new local copy.
pub const SERVICES_MARKER: &str = "application/x-cutefish-clipboard";

/// Text MIME aliases in source-priority order (highest fidelity first).
pub const TEXT_MIMES: &[&str] = &[TEXT_UTF8, TEXT_PLAIN, UTF8_STRING, STRING, TEXT];

/// Image MIME aliases, highest fidelity first. All decode to PNG.
pub const IMAGE_MIMES: &[&str] = &[PNG, BMP, TIFF, JPEG, GIF];

/// MIME types of a local file selection, the common one first: `text/uri-list`
/// is what most apps offer, `x-special/gnome-copied-files` what GTK file
/// managers offer.
pub const FILE_MIMES: &[&str] = &[URI_LIST, GNOME_COPIED];

/// Registered id of "HTML Format" in the format lists this server sends. The
/// remote keys registered formats by name; the id only has to be unique within
/// a FormatList and stable for this server.
pub const HTML_ID: ClipboardFormatId = ClipboardFormatId(0xC0FC);

pub fn text_mimes() -> Vec<String> {
    TEXT_MIMES.iter().map(|mime| (*mime).to_string()).collect()
}

pub fn file_mimes() -> Vec<String> {
    FILE_MIMES.iter().map(|mime| (*mime).to_string()).collect()
}

/// What the RDP side advertises for a local selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Advertisement {
    /// Nothing the RDP side can represent.
    Nothing,
    /// A list of clipboard formats.
    Formats(Vec<ClipboardFormat>),
    /// Files: advertised as a FileGroupDescriptorW, which carries the list itself.
    Files,
}

/// The RDP formats for a local selection, in priority order.
pub fn advertisement_for(formats: &[String]) -> Advertisement {
    let offers = |predicate: fn(&str) -> bool| formats.iter().any(|mime| predicate(mime));
    if offers(is_files) {
        return Advertisement::Files;
    }
    let mut result = Vec::new();
    if offers(is_text) {
        result.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
    }
    if offers(is_html) {
        result.push(ClipboardFormat::new(HTML_ID).with_name(ClipboardFormatName::HTML));
    }
    if offers(is_image) {
        result.push(ClipboardFormat::new(ClipboardFormatId::CF_DIBV5));
        result.push(ClipboardFormat::new(ClipboardFormatId::CF_DIB));
    }
    if result.is_empty() {
        Advertisement::Nothing
    } else {
        Advertisement::Formats(result)
    }
}

/// The local MIME to read for an RDP format this server advertised.
/// `None` for formats the adapter does not serve; file lists and drop effects
/// are answered by the IronRDP core and never get here.
pub fn local_mime_for(format: ClipboardFormatId) -> Option<&'static str> {
    match format {
        ClipboardFormatId::CF_UNICODETEXT => Some(TEXT_UTF8),
        ClipboardFormatId::CF_DIB | ClipboardFormatId::CF_DIBV5 => Some(PNG),
        HTML_ID => Some(HTML),
        _ => None,
    }
}

/// The offered MIME type to read when the RDP side needs `wanted`: the exact
/// offer, or the best offered member of the same family. This is the reading
/// half of [`advertisement_for`], so an offer that qualified for a format is
/// always found again when the client asks for it.
pub fn resolve_local<'a>(offered: &'a [String], wanted: &str) -> Option<&'a str> {
    let find = |predicate: &dyn Fn(&str) -> bool| {
        offered
            .iter()
            .find(|mime| predicate(mime))
            .map(String::as_str)
    };
    if is_text(wanted) {
        return find(&|mime| is_text(mime) && !is_latin1(mime)).or_else(|| find(&is_text));
    }
    if is_html(wanted) {
        return find(&is_html);
    }
    if is_image(wanted) {
        return IMAGE_MIMES
            .iter()
            .find_map(|candidate| find(&|mime| mime == *candidate));
    }
    if is_files(wanted) {
        return find(&|mime| mime == wanted).or_else(|| find(&is_files));
    }
    find(&|mime| mime == wanted)
}

/// Whether `mime_type` carries text this server can decode: UTF-8 (`text/plain`
/// with a UTF-8 or absent charset, `UTF8_STRING`) or Latin-1 ([`is_latin1`]).
pub fn is_text(mime_type: &str) -> bool {
    is_latin1(mime_type) || mime_type == UTF8_STRING || is_utf8_plain_text(mime_type)
}

/// Whether text in `mime_type` is Latin-1: the X11 `STRING`/`TEXT` aliases, or
/// a `text/plain` that says so. Other charsets are not assumed to be anything,
/// so they are not treated as text at all.
fn is_latin1(mime_type: &str) -> bool {
    matches!(mime_type, STRING | TEXT)
        || (is_plain_text(mime_type)
            && charset(mime_type).is_some_and(|charset| {
                matches_charset(charset, &["iso-8859-1", "iso8859-1", "latin1", "latin-1"])
            }))
}

/// Whether `mime_type` is `text/plain` encoded as UTF-8 (ASCII included).
fn is_utf8_plain_text(mime_type: &str) -> bool {
    is_plain_text(mime_type)
        && charset(mime_type)
            .is_none_or(|charset| matches_charset(charset, &["utf-8", "utf8", "us-ascii"]))
}

fn is_plain_text(mime_type: &str) -> bool {
    mime_family(mime_type) == Some(TEXT_PLAIN)
}

fn matches_charset(charset: &str, names: &[&str]) -> bool {
    names.iter().any(|name| charset.eq_ignore_ascii_case(name))
}

pub fn is_html(mime_type: &str) -> bool {
    mime_family(mime_type) == Some(HTML)
}

pub fn is_image(mime_type: &str) -> bool {
    IMAGE_MIMES.contains(&mime_type)
}

pub fn is_files(mime_type: &str) -> bool {
    FILE_MIMES.contains(&mime_type)
}

/// Decode a text payload as UTF-8, or as Latin-1 for the X11 aliases. Invalid
/// input is an explicit error, never lossy.
pub fn decode_text(mime_type: &str, data: Vec<u8>) -> Result<String, String> {
    if is_latin1(mime_type) {
        return Ok(data.into_iter().map(char::from).collect());
    }
    String::from_utf8(data)
        .map_err(|err| format!("clipboard text ({mime_type}) is not valid UTF-8: {err}"))
}

/// Strip MIME parameters (`text/plain;charset=utf-8` -> `text/plain`).
fn mime_family(mime_type: &str) -> Option<&str> {
    mime_type
        .split(';')
        .next()
        .map(str::trim)
        .filter(|family| !family.is_empty())
}

/// The `charset` parameter of a MIME type, if any.
fn charset(mime_type: &str) -> Option<&str> {
    mime_type.split(';').skip(1).find_map(|param| {
        param
            .trim()
            .strip_prefix("charset=")
            .map(|charset| charset.trim_matches('"'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn text_mimes_are_in_priority_order() {
        assert_eq!(TEXT_MIMES[0], TEXT_UTF8);
        assert_eq!(text_mimes().len(), 5);
    }

    #[test]
    fn text_is_recognized_by_family_and_charset() {
        assert!(is_text(TEXT_UTF8));
        assert!(is_text("text/plain;charset=UTF-8"));
        assert!(is_text(TEXT_PLAIN));
        assert!(is_text(UTF8_STRING));
        assert!(is_text(STRING));
        assert!(is_text("text/plain;charset=ISO-8859-1"));
        assert!(!is_text("text/plain;charset=gbk"));
        assert!(!is_text(HTML));
        assert!(!is_text("text/html;charset=iso-8859-1"));
        assert!(!is_text(PNG));
        assert!(!is_text("application/x-unknown"));
    }

    #[test]
    fn string_is_decoded_as_latin1() {
        assert_eq!(decode_text(STRING, vec![0xE9]).unwrap(), "é");
        assert_eq!(
            decode_text("text/plain;charset=iso-8859-1", vec![0xE9]).unwrap(),
            "é"
        );
    }

    #[test]
    fn invalid_utf8_is_an_error() {
        assert!(decode_text(TEXT_UTF8, vec![0xFF]).is_err());
    }

    #[test]
    fn text_selection_maps_to_unicode_only() {
        let formats = fmt(&[TEXT_UTF8, TEXT_PLAIN, UTF8_STRING, SERVICES_MARKER]);
        match advertisement_for(&formats) {
            Advertisement::Formats(formats) => {
                assert_eq!(formats.len(), 1);
                assert_eq!(formats[0].id, ClipboardFormatId::CF_UNICODETEXT);
            }
            other => panic!("expected formats, got {other:?}"),
        }
    }

    #[test]
    fn every_text_alias_advertises_unicode_text() {
        for alias in [
            TEXT_PLAIN,
            UTF8_STRING,
            STRING,
            TEXT,
            "text/plain;charset=utf-8",
        ] {
            assert!(
                matches!(
                    advertisement_for(&fmt(&[alias])),
                    Advertisement::Formats(formats) if formats.len() == 1
                ),
                "{alias} must advertise one RDP format"
            );
        }
    }

    #[test]
    fn html_and_image_map_to_registered_and_dib_formats() {
        let Advertisement::Formats(formats) = advertisement_for(&fmt(&["text/html;utf8", JPEG]))
        else {
            panic!("expected formats");
        };
        assert_eq!(formats.len(), 3);
        assert_eq!(formats[0].id, HTML_ID);
        assert_eq!(
            formats[0].name.as_ref().map(|n| n.value()),
            Some("HTML Format")
        );
        assert_eq!(formats[1].id, ClipboardFormatId::CF_DIBV5);
        assert_eq!(formats[2].id, ClipboardFormatId::CF_DIB);
    }

    #[test]
    fn file_selection_is_advertised_as_files() {
        assert_eq!(advertisement_for(&fmt(&[URI_LIST])), Advertisement::Files);
        assert_eq!(
            advertisement_for(&fmt(&[GNOME_COPIED])),
            Advertisement::Files
        );
    }

    #[test]
    fn unknown_selection_is_not_advertised() {
        assert_eq!(
            advertisement_for(&fmt(&["application/x-unknown"])),
            Advertisement::Nothing
        );
        assert_eq!(advertisement_for(&[]), Advertisement::Nothing);
    }

    #[test]
    fn incoming_formats_map_to_local_mimes() {
        assert_eq!(
            local_mime_for(ClipboardFormatId::CF_UNICODETEXT),
            Some(TEXT_UTF8)
        );
        assert_eq!(local_mime_for(ClipboardFormatId::CF_DIBV5), Some(PNG));
        assert_eq!(local_mime_for(ClipboardFormatId::CF_DIB), Some(PNG));
        assert_eq!(local_mime_for(HTML_ID), Some(HTML));
        assert_eq!(local_mime_for(ClipboardFormatId::CF_TEXT), None);
        assert_eq!(local_mime_for(ClipboardFormatId(0xC0FE)), None);
    }

    #[test]
    fn resolve_prefers_the_exact_offer() {
        let offered = fmt(&[STRING, TEXT_UTF8]);
        assert_eq!(resolve_local(&offered, TEXT_UTF8), Some(TEXT_UTF8));
        assert_eq!(resolve_local(&offered, URI_LIST), None);
    }

    #[test]
    fn resolve_finds_a_text_alias_that_justified_the_advertisement() {
        // advertisement_for announced CF_UNICODETEXT for each of these; the
        // read for text/plain;charset=utf-8 must find something to read.
        for alias in [TEXT_PLAIN, UTF8_STRING, STRING, TEXT] {
            let offered = fmt(&["application/x-qt-image", alias]);
            assert_eq!(
                resolve_local(&offered, TEXT_UTF8),
                Some(alias),
                "{alias} was advertised as text but cannot be read"
            );
        }
    }

    #[test]
    fn resolve_ranks_utf8_over_latin1_and_png_over_other_images() {
        let offered = fmt(&[STRING, TEXT_PLAIN]);
        assert_eq!(resolve_local(&offered, TEXT_UTF8), Some(TEXT_PLAIN));
        let offered = fmt(&[JPEG, PNG]);
        assert_eq!(resolve_local(&offered, PNG), Some(PNG));
        let offered = fmt(&[JPEG, BMP]);
        assert_eq!(resolve_local(&offered, PNG), Some(BMP));
        assert_eq!(resolve_local(&fmt(&[HTML]), JPEG), None);
    }

    #[test]
    fn resolve_ignores_html_parameters() {
        assert_eq!(
            resolve_local(&fmt(&["text/html;utf8"]), HTML),
            Some("text/html;utf8")
        );
    }

    #[test]
    fn resolve_finds_the_file_selection_the_advertisement_was_built_on() {
        // A GTK file manager may offer the GNOME variant alone.
        let offered = fmt(&[GNOME_COPIED]);
        assert_eq!(advertisement_for(&offered), Advertisement::Files);
        assert_eq!(resolve_local(&offered, URI_LIST), Some(GNOME_COPIED));
        let offered = fmt(&[URI_LIST, GNOME_COPIED]);
        assert_eq!(resolve_local(&offered, URI_LIST), Some(URI_LIST));
        assert_eq!(resolve_local(&offered, GNOME_COPIED), Some(GNOME_COPIED));
        assert_eq!(resolve_local(&fmt(&[PNG]), URI_LIST), None);
    }
}
