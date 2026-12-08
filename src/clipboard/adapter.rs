//! Adapters between the domain [`Selection`] and the RDP wire formats.
//!
//! This is the only place that encodes/decodes clipboard payloads. Format
//! *selection* (which RDP format to advertise for which MIME) lives in
//! [`super::mime`]; this module turns the bytes into the chosen format.

use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, OwnedFormatDataResponse,
};
use ironrdp_cliprdr_format::{bitmap, html};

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
        // Bitmap: the worker normalizes image aliases to PNG before replying,
        // but normalize here too so callers can pass raw JPEG/GIF/TIFF safely.
        ClipboardFormatId::CF_DIBV5 | ClipboardFormatId::CF_DIB
            if mime_type != mime::PNG && mime::IMAGE_MIMES.contains(&mime_type) =>
        {
            let png = any_image_to_png(&bytes)?;
            let dib = if format_id == ClipboardFormatId::CF_DIBV5 {
                bitmap::png_to_cf_dibv5(&png)
            } else {
                bitmap::png_to_cf_dib(&png)
            }
            .map_err(|err| Error::Clipboard {
                operation: "convert clipboard image to RDP bitmap",
                reason: err.to_string(),
            })?;
            Ok(OwnedFormatDataResponse::new_data(dib))
        }
        // Local text/html is a plain fragment; wrap it into CF_HTML on the wire.
        id if id == mime::HTML_ID && mime_type == mime::HTML => {
            let fragment = String::from_utf8(bytes).map_err(|err| Error::Clipboard {
                operation: "encode local clipboard HTML for RDP",
                reason: format!("HTML is not valid UTF-8: {err}"),
            })?;
            Ok(OwnedFormatDataResponse::new_data(
                html::plain_html_to_cf_html(&fragment).into_bytes(),
            ))
        }
        _ => Ok(OwnedFormatDataResponse::new_data(bytes)),
    }
}

/// Decode an RDP `FormatData` response into a domain selection kind.
pub fn from_rdp_data(format: &ClipboardFormat, data: &[u8]) -> Result<Option<SelectionKind>> {
    // HTML is a registered format: its id is chosen by the advertiser, so the
    // name is authoritative (the id fallback handles our own HTML_ID).
    let is_html = format.name.as_ref().map(|n| n.value())
        == Some(ClipboardFormatName::HTML.value())
        || format.id == mime::HTML_ID;
    if is_html {
        let fragment = html::cf_html_to_plain_html(data).map_err(|err| Error::Clipboard {
            operation: "decode CF_HTML",
            reason: err.to_string(),
        })?;
        return Ok(Some(SelectionKind::Html {
            html: fragment.to_owned(),
        }));
    }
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

/// Decode any supported raster image (PNG/JPEG/GIF/TIFF/BMP) into PNG bytes.
/// GIF animated content uses its first frame. This is the single conversion
/// point that lets the RDP side use one PNG -> CF_DIB path for every image.
pub fn any_image_to_png(bytes: &[u8]) -> Result<Vec<u8>> {
    use image::ImageReader;
    use std::io::Cursor;
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| Error::Clipboard {
            operation: "detect clipboard image format",
            reason: err.to_string(),
        })?;
    let decoded = reader.decode().map_err(|err| Error::Clipboard {
        operation: "decode clipboard image",
        reason: err.to_string(),
    })?;
    let mut out = Cursor::new(Vec::new());
    decoded
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|err| Error::Clipboard {
            operation: "encode clipboard image as PNG",
            reason: err.to_string(),
        })?;
    Ok(out.into_inner())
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
    fn image_alias_to_png_is_idempotent() {
        // Generate a valid JPEG via image, then normalize it to PNG twice.
        let img = image::DynamicImage::new_rgb8(2, 2);
        let mut jpeg = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        let png = any_image_to_png(&jpeg).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(any_image_to_png(&png).unwrap(), png);
    }

    #[test]
    fn html_fragment_roundtrips_through_cf_html() {
        let format = ClipboardFormat::new(mime::HTML_ID).with_name(ClipboardFormatName::HTML);
        // Outbound: local plain fragment -> CF_HTML wire bytes.
        let wire = encode_local_bytes(mime::HTML_ID, mime::HTML, b"<b>hello</b>".to_vec()).unwrap();
        assert!(String::from_utf8_lossy(wire.data()).contains("Version:0.9"));
        // Inbound: CF_HTML wire bytes -> plain fragment.
        let decoded = from_rdp_data(&format, wire.data()).unwrap().unwrap();
        assert_eq!(
            decoded,
            SelectionKind::Html {
                html: "<b>hello</b>".into()
            }
        );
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

    #[test]
    fn malformed_images_never_panic() {
        // Truncated/garbage payloads must return Err, not panic.
        let cases: [&[u8]; 5] = [
            b"",
            b"\x89PNG\r\n\x1a\n",               // PNG header only
            b"\xff\xd8\xff",                    // JPEG magic only
            b"GIF89a",                          // GIF magic only
            b"II*\x00 garbage garbage garbage", // broken TIFF
        ];
        for case in cases {
            let _ = any_image_to_png(case); // must not panic
        }
    }

    #[test]
    fn malformed_cf_html_never_panic() {
        let cases: [&[u8]; 4] = [
            b"",
            b"not html at all",
            b"Version:0.9\r\nStartHTML:999999\r\nEndHTML:1\r\nbroken",
            b"Version:9.9\r\nStartHTML:abc\r\n",
        ];
        for case in cases {
            // Both directions must tolerate malformed input.
            let _ = html::cf_html_to_plain_html(case);
            let _ = from_rdp_data(
                &ClipboardFormat::new(mime::HTML_ID).with_name(ClipboardFormatName::HTML),
                case,
            );
        }
    }
}
