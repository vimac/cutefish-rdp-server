//! Adapters between the domain [`Selection`] and the RDP wire formats.
//!
//! This is the only place that encodes/decodes clipboard payloads. Format
//! *selection* (which RDP format to advertise for which MIME) lives in
//! [`super::mime`]; this module turns the bytes into the chosen format.

use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, OwnedFormatDataResponse};
use ironrdp_cliprdr_format::bitmap;

use super::mime;
use super::DataResponse;
use super::SelectionKind;
use crate::error::{Error, Result};

/// Convert one representation of a local selection into RDP `FormatData`.
/// Returns `None` when the selection does not carry the requested format.
pub fn to_rdp_data(
    kind: &SelectionKind,
    format: &ClipboardFormat,
) -> Result<Option<OwnedFormatDataResponse>> {
    let response = match (kind, format.id) {
        (SelectionKind::Text(text), ClipboardFormatId::CF_UNICODETEXT) => {
            Some(OwnedFormatDataResponse::new_unicode_string(text))
        }
        (SelectionKind::Text(text), ClipboardFormatId::CF_TEXT) => {
            Some(OwnedFormatDataResponse::new_string(text))
        }
        (SelectionKind::Image { png }, ClipboardFormatId::CF_DIBV5) => {
            Some(OwnedFormatDataResponse::new_data(
                bitmap::png_to_cf_dibv5(png).map_err(|err| Error::Clipboard {
                    operation: "convert PNG to CF_DIBV5",
                    reason: err.to_string(),
                })?,
            ))
        }
        (SelectionKind::Image { png }, ClipboardFormatId::CF_DIB) => {
            Some(OwnedFormatDataResponse::new_data(
                bitmap::png_to_cf_dib(png).map_err(|err| Error::Clipboard {
                    operation: "convert PNG to CF_DIB",
                    reason: err.to_string(),
                })?,
            ))
        }
        _ => None,
    };
    Ok(response)
}

/// Encode raw local clipboard bytes into the requested RDP format.
/// CF_UNICODETEXT requires UTF-16LE; sending raw UTF-8 makes Windows/macOS
/// clients mis-parse the payload (or hang). Text read from the local
/// clipboard is UTF-8 and must be transcoded here.
pub fn encode_local_bytes(
    format_id: ClipboardFormatId,
    mime_type: &str,
    bytes: Vec<u8>,
) -> Result<OwnedFormatDataResponse> {
    match format_id {
        ClipboardFormatId::CF_UNICODETEXT | ClipboardFormatId::CF_TEXT => {
            let text = mime::decode_text(mime_type, &bytes).map_err(|reason| Error::Clipboard {
                operation: "encode local clipboard text for RDP",
                reason,
            })?;
            Ok(if format_id == ClipboardFormatId::CF_UNICODETEXT {
                OwnedFormatDataResponse::new_unicode_string(&text)
            } else {
                OwnedFormatDataResponse::new_string(&text)
            })
        }
        _ => Ok(OwnedFormatDataResponse::new_data(bytes)),
    }
}

/// Decode an RDP `FormatData` response into a domain selection kind.
pub fn from_rdp_data(format: &ClipboardFormat, data: &[u8]) -> Result<Option<SelectionKind>> {
    let kind = match format.id {
        ClipboardFormatId::CF_UNICODETEXT => {
            let text =
                String::from_utf16(&decode_utf16_le(data)).map_err(|err| Error::Clipboard {
                    operation: "decode CF_UNICODETEXT",
                    reason: err.to_string(),
                })?;
            SelectionKind::Text(text)
        }
        ClipboardFormatId::CF_TEXT => {
            let text = String::from_utf8_lossy(data).into_owned();
            SelectionKind::Text(text)
        }
        ClipboardFormatId::CF_DIBV5 => SelectionKind::Image {
            png: bitmap::dibv5_to_png(data).map_err(|err| Error::Clipboard {
                operation: "convert CF_DIBV5 to PNG",
                reason: err.to_string(),
            })?,
        },
        ClipboardFormatId::CF_DIB => SelectionKind::Image {
            png: bitmap::dib_to_png(data).map_err(|err| Error::Clipboard {
                operation: "convert CF_DIB to PNG",
                reason: err.to_string(),
            })?,
        },
        _ => return Ok(None),
    };
    Ok(Some(kind))
}

/// Decode a UTF-16LE byte slice, tolerating a trailing null terminator.
fn decode_utf16_le(data: &[u8]) -> Vec<u16> {
    data.chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&unit| unit != 0)
        .collect()
}

/// Turn a payload read from the local clipboard into a `DataResponse`.
pub fn local_data(kind: &SelectionKind, mime_type: &str) -> Result<DataResponse> {
    let data = match (kind, mime_type) {
        (SelectionKind::Text(text), _) if mime::TEXT_MIMES.contains(&mime_type) => {
            text.as_bytes().to_vec()
        }
        (SelectionKind::Image { png }, mime::PNG) => png.clone(),
        (SelectionKind::Html { html }, mime::HTML) => html.as_bytes().to_vec(),
        _ => {
            return Err(Error::Clipboard {
                operation: "read local clipboard data",
                reason: format!("selection has no representation for {mime_type}"),
            })
        }
    };
    Ok(DataResponse { data })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16le_decode_stops_at_null() {
        let bytes = [b'h' as u8, 0, b'i' as u8, 0, 0, 0];
        assert_eq!(decode_utf16_le(&bytes), vec![0x68, 0x69]);
    }

    #[test]
    fn unicode_text_roundtrip() {
        let format = ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT);
        let encoded = to_rdp_data(&SelectionKind::Text("hello".into()), &format)
            .unwrap()
            .unwrap();
        let decoded = from_rdp_data(&format, encoded.data()).unwrap().unwrap();
        assert_eq!(decoded, SelectionKind::Text("hello".into()));
    }

    #[test]
    fn local_text_data() {
        let response = local_data(&SelectionKind::Text("hi".into()), mime::TEXT_UTF8).unwrap();
        assert_eq!(response.data, b"hi");
    }

    #[test]
    fn utf8_bytes_are_encoded_as_utf16le_for_unicode_text() {
        // CF_UNICODETEXT must be UTF-16LE; raw UTF-8 makes clients mis-parse.
        let response = encode_local_bytes(
            ClipboardFormatId::CF_UNICODETEXT,
            mime::TEXT_UTF8,
            "hi".as_bytes().to_vec(),
        )
        .unwrap();
        assert_eq!(response.data(), &[b'h', 0, b'i', 0, 0, 0]);
        let decoded = from_rdp_data(
            &ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            response.data(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(decoded, SelectionKind::Text("hi".into()));
    }

    #[test]
    fn latin1_string_is_transcoded_to_unicode() {
        let response = encode_local_bytes(
            ClipboardFormatId::CF_UNICODETEXT,
            mime::STRING,
            vec![0xE9], // é in Latin-1
        )
        .unwrap();
        let decoded = from_rdp_data(
            &ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            response.data(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(decoded, SelectionKind::Text("é".into()));
    }
}
