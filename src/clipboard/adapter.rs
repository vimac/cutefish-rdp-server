//! Adapters between the domain values and the RDP wire formats.
//!
//! This is the only place that encodes/decodes clipboard payloads. Which RDP
//! format to advertise for which MIME is decided in [`super::mime`]; this
//! module turns the bytes into the chosen format.

use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, OwnedFormatDataResponse,
};
use ironrdp_cliprdr_format::{bitmap, html};

use super::mime;
use crate::error::{Error, Result};

/// One representation decoded from the RDP client's clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    Text(String),
    /// An HTML fragment, without the CF_HTML header.
    Html(String),
    Png(Vec<u8>),
}

/// Encode bytes read from the local clipboard into the RDP format the client
/// asked for. `mime_type` is the MIME type the bytes were actually read as.
pub fn encode_local(
    format_id: ClipboardFormatId,
    mime_type: &str,
    bytes: Vec<u8>,
) -> Result<OwnedFormatDataResponse> {
    match format_id {
        ClipboardFormatId::CF_UNICODETEXT if mime::is_text(mime_type) => {
            let text = mime::decode_text(mime_type, bytes)
                .map_err(|reason| clipboard("encode local clipboard text for RDP", reason))?;
            Ok(OwnedFormatDataResponse::new_unicode_string(&text))
        }
        ClipboardFormatId::CF_DIBV5 | ClipboardFormatId::CF_DIB if mime::is_image(mime_type) => {
            let png = if mime_type == mime::PNG {
                bytes
            } else {
                image_to_png(&bytes)?
            };
            let dib = if format_id == ClipboardFormatId::CF_DIBV5 {
                bitmap::png_to_cf_dibv5(&png)
            } else {
                bitmap::png_to_cf_dib(&png)
            }
            .map_err(|err| clipboard("convert the clipboard image to an RDP bitmap", err))?;
            Ok(OwnedFormatDataResponse::new_data(dib))
        }
        id if id == mime::HTML_ID && mime::is_html(mime_type) => {
            let fragment = String::from_utf8(bytes).map_err(|err| {
                clipboard(
                    "encode local clipboard HTML for RDP",
                    format!("HTML is not valid UTF-8: {err}"),
                )
            })?;
            Ok(OwnedFormatDataResponse::new_data(
                html::plain_html_to_cf_html(&fragment).into_bytes(),
            ))
        }
        _ => Err(clipboard(
            "encode local clipboard data for RDP",
            format!("format {} cannot carry {mime_type}", format_id.value()),
        )),
    }
}

/// Decode one `FormatDataResponse` from the RDP client into a representation.
/// `Ok(None)` for formats this server does not consume.
pub fn decode_remote(format: &ClipboardFormat, data: &[u8]) -> Result<Option<Decoded>> {
    // HTML is a registered format: its id is chosen by the client, so the name
    // is the only thing that identifies it.
    let decoded = if format.name.as_ref().map(|name| name.value())
        == Some(ClipboardFormatName::HTML.value())
    {
        Decoded::Html(
            html::cf_html_to_plain_html(data)
                .map_err(|err| clipboard("decode CF_HTML", err))?
                .to_owned(),
        )
    } else {
        match format.id {
            ClipboardFormatId::CF_UNICODETEXT => Decoded::Text(decode_unicode_text(data)?),
            ClipboardFormatId::CF_DIBV5 => Decoded::Png(
                bitmap::dibv5_to_png(&opaque_dibv5(data))
                    .map_err(|err| clipboard("convert CF_DIBV5 to PNG", err))?,
            ),
            ClipboardFormatId::CF_DIB => Decoded::Png(
                bitmap::dib_to_png(data).map_err(|err| clipboard("convert CF_DIB to PNG", err))?,
            ),
            _ => return Ok(None),
        }
    };
    Ok(Some(decoded))
}

/// Decode a supported raster image (PNG/JPEG/GIF/TIFF/BMP) into PNG bytes.
/// Animated GIF uses its first frame. The RDP side needs one PNG -> CF_DIB
/// path, so every other image format is normalized here.
pub fn image_to_png(bytes: &[u8]) -> Result<Vec<u8>> {
    use image::ImageReader;
    use std::io::Cursor;
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| clipboard("detect the clipboard image format", err))?;
    let decoded = reader
        .decode()
        .map_err(|err| clipboard("decode the clipboard image", err))?;
    let mut out = Cursor::new(Vec::new());
    decoded
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|err| clipboard("encode the clipboard image as PNG", err))?;
    Ok(out.into_inner())
}

fn decode_unicode_text(data: &[u8]) -> Result<String> {
    if data.is_empty() {
        return Err(clipboard("decode CF_UNICODETEXT", "the payload is empty"));
    }
    if !data.len().is_multiple_of(2) {
        return Err(clipboard(
            "decode CF_UNICODETEXT",
            format!(
                "the payload is {} bytes long, not a whole number of 16-bit units",
                data.len()
            ),
        ));
    }
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        // The text is null-terminated; stop at the terminator.
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16(&units).map_err(|err| {
        clipboard(
            "decode CF_UNICODETEXT",
            format!("the text is not valid UTF-16: {err}"),
        )
    })
}

/// Size of a [BITMAPV5HEADER], after which the pixels of a `CF_DIBV5` follow.
const V5_HEADER_SIZE: usize = 124;
/// Byte offset of `bV5AlphaMask` in a `CF_DIBV5` payload ([BITMAPV5HEADER]).
const V5_ALPHA_MASK: usize = 52;
/// `BI_BITFIELDS`: the three color masks may follow the header.
const BI_BITFIELDS: u32 = 3;
/// The color masks of a BGR bitmap, as stored after a `BI_BITFIELDS` header.
const BGR_MASKS: [u8; 12] = [0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0];

/// Makes a 32-bit `CF_DIBV5` that declares no alpha channel opaque.
///
/// Windows leaves the fourth byte of such a pixel undefined, and it is zero for
/// screenshots and most GDI applications; taken for alpha it turns the whole
/// image transparent. The byte only means alpha when `bV5AlphaMask` is set, so
/// without a mask it is forced to 0xFF before the conversion. The IronRDP
/// converter has no such rule and the pin is read-only, hence this adapter.
fn opaque_dibv5(dib: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let u32_at = |offset: usize| {
        dib.get(offset..offset + 4)
            .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
            .map(u32::from_le_bytes)
    };
    let u16_at = |offset: usize| {
        dib.get(offset..offset + 2)
            .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
            .map(u16::from_le_bytes)
    };
    // 24-bit pixels have no fourth byte, and a set mask means it really is alpha.
    if u16_at(14) != Some(32) || u32_at(V5_ALPHA_MASK) != Some(0) {
        return std::borrow::Cow::Borrowed(dib);
    }
    let masks_follow = u32_at(16) == Some(BI_BITFIELDS)
        && dib.get(V5_HEADER_SIZE..V5_HEADER_SIZE + BGR_MASKS.len()) == Some(&BGR_MASKS);
    let pixels = V5_HEADER_SIZE + if masks_follow { BGR_MASKS.len() } else { 0 };
    let mut dib = dib.to_vec();
    // Like the converter, the header size is fixed: `bV5Size` comes from the
    // client and is not where the pixels are looked up. A color table would
    // be rejected by the converter, so the pixels start right here.
    if let Some(pixels) = dib.get_mut(pixels..) {
        for pixel in pixels.chunks_exact_mut(4) {
            pixel[3] = 0xFF;
        }
    }
    std::borrow::Cow::Owned(dib)
}

fn clipboard(operation: &'static str, reason: impl std::fmt::Display) -> Error {
    Error::Clipboard {
        operation,
        reason: reason.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html_format() -> ClipboardFormat {
        ClipboardFormat::new(mime::HTML_ID).with_name(ClipboardFormatName::HTML)
    }

    fn unicode(format_id: ClipboardFormatId) -> ClipboardFormat {
        ClipboardFormat::new(format_id)
    }

    /// A one-row `CF_DIBV5`: 124-byte [BITMAPV5HEADER], then BGRA pixels bottom-up.
    fn dibv5(compression: u32, alpha_mask: u32, pixels: &[[u8; 4]]) -> Vec<u8> {
        let mut dib = vec![0u8; 124];
        for (offset, value) in [
            (0, 124),                 // bV5Size
            (4, pixels.len() as u32), // bV5Width
            (8, 1),                   // bV5Height
            (16, compression),
            (20, 4 * pixels.len() as u32), // bV5SizeImage
            (40, 0x00FF0000),              // bV5RedMask
            (44, 0x0000FF00),              // bV5GreenMask
            (48, 0x000000FF),              // bV5BlueMask
            (V5_ALPHA_MASK, alpha_mask),
            (56, 0x7352_4742), // bV5CSType = 'sRGB'
        ] {
            dib[offset..offset + 4].copy_from_slice(&u32::to_le_bytes(value));
        }
        dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
        dib[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
        dib.extend(pixels.iter().flat_map(|pixel| pixel.iter().copied()));
        dib
    }

    /// The same DIB with the three color masks stored after the header, the
    /// other layout Windows uses for `BI_BITFIELDS`.
    fn with_masks_after_header(dib: &[u8]) -> Vec<u8> {
        let mut with_masks = dib[..124].to_vec();
        with_masks.extend(BGR_MASKS);
        with_masks.extend(&dib[124..]);
        with_masks
    }

    fn decode_dibv5(dib: &[u8]) -> image::DynamicImage {
        let decoded = decode_remote(&unicode(ClipboardFormatId::CF_DIBV5), dib)
            .unwrap()
            .unwrap();
        let Decoded::Png(png) = decoded else {
            panic!("expected PNG")
        };
        image::load_from_memory(&png).unwrap()
    }

    #[test]
    fn unicode_text_roundtrip() {
        let format = unicode(ClipboardFormatId::CF_UNICODETEXT);
        let encoded = encode_local(
            ClipboardFormatId::CF_UNICODETEXT,
            mime::TEXT_UTF8,
            "héllo".into(),
        )
        .unwrap();
        // CF_UNICODETEXT is UTF-16LE with a null terminator; raw UTF-8 would mis-parse.
        assert_eq!(
            encoded.data(),
            &[0x68, 0, 0xE9, 0, 0x6C, 0, 0x6C, 0, 0x6F, 0, 0, 0]
        );
        let decoded = decode_remote(&format, encoded.data()).unwrap().unwrap();
        assert_eq!(decoded, Decoded::Text("héllo".into()));
    }

    #[test]
    fn text_alias_is_read_as_its_own_charset() {
        let encoded =
            encode_local(ClipboardFormatId::CF_UNICODETEXT, mime::STRING, vec![0xE9]).unwrap();
        let decoded = decode_remote(&unicode(ClipboardFormatId::CF_UNICODETEXT), encoded.data())
            .unwrap()
            .unwrap();
        assert_eq!(decoded, Decoded::Text("é".into()));
    }

    #[test]
    fn png_roundtrips_through_both_dib_formats_pixel_exact() {
        let img = image::DynamicImage::new_rgb8(2, 2);
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        for format_id in [ClipboardFormatId::CF_DIB, ClipboardFormatId::CF_DIBV5] {
            let encoded = encode_local(format_id, mime::PNG, png.clone()).unwrap();
            let decoded = decode_remote(&unicode(format_id), encoded.data())
                .unwrap()
                .unwrap();
            let Decoded::Png(roundtripped) = decoded else {
                panic!("expected PNG")
            };
            assert_eq!(
                image::load_from_memory(&roundtripped).unwrap().to_rgb8(),
                img.to_rgb8(),
                "{format_id:?}"
            );
        }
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
        let png = image_to_png(&jpeg).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(image_to_png(&png).unwrap(), png);
    }

    #[test]
    fn html_fragment_roundtrips_through_cf_html() {
        // Outbound: local plain fragment -> CF_HTML wire bytes.
        let wire = encode_local(mime::HTML_ID, mime::HTML, b"<b>hello</b>".to_vec()).unwrap();
        assert!(String::from_utf8_lossy(wire.data()).contains("Version:0.9"));
        // Inbound: CF_HTML wire bytes -> plain fragment.
        let decoded = decode_remote(&html_format(), wire.data()).unwrap().unwrap();
        assert_eq!(decoded, Decoded::Html("<b>hello</b>".into()));
    }

    #[test]
    fn dibv5_without_alpha_mask_is_opaque() {
        // A screenshot-like DIB: 32 bpp, zero in the unused fourth byte.
        for dib in [
            dibv5(0, 0, &[[10, 20, 30, 0], [40, 50, 60, 0]]),
            with_masks_after_header(&dibv5(BI_BITFIELDS, 0, &[[10, 20, 30, 0], [40, 50, 60, 0]])),
        ] {
            // Opaque: every pixel keeps its color and has alpha 255.
            assert_eq!(
                decode_dibv5(&dib).to_rgba8().get_pixel(0, 0).0,
                [30, 20, 10, 255]
            );
        }
    }

    #[test]
    fn dibv5_with_alpha_mask_keeps_alpha() {
        let dib = dibv5(0, 0xFF00_0000, &[[10, 20, 30, 0x80]]);
        assert_eq!(decode_dibv5(&dib).color(), image::ColorType::Rgba8);
        let dib = with_masks_after_header(&dibv5(BI_BITFIELDS, 0xFF00_0000, &[[10, 20, 30, 0x80]]));
        assert_eq!(decode_dibv5(&dib).color(), image::ColorType::Rgba8);
    }

    #[test]
    fn formats_this_server_does_not_serve_are_rejected() {
        let error =
            encode_local(ClipboardFormatId::CF_TEXT, mime::TEXT_UTF8, b"x".to_vec()).unwrap_err();
        assert!(error.to_string().contains("cannot carry"), "{error}");
        let error =
            encode_local(ClipboardFormatId::CF_UNICODETEXT, mime::PNG, Vec::new()).unwrap_err();
        assert!(error.to_string().contains("cannot carry"), "{error}");
        assert_eq!(
            decode_remote(&unicode(ClipboardFormatId::CF_TEXT), b"x").unwrap(),
            None
        );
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
            let _ = image_to_png(case); // must not panic
        }
        assert!(decode_remote(&unicode(ClipboardFormatId::CF_DIBV5), &[0; 200]).is_err());
    }

    #[test]
    fn a_dibv5_with_a_lie_in_its_size_field_does_not_panic() {
        // `bV5Size` is whatever the client says. The converter rejects values
        // it does not know; making the pixel offset depend on it must not
        // panic here, whatever the converter answers.
        let mut dib = dibv5(0, 0, &[[10, 20, 30, 0]]);
        dib[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        let _ = decode_remote(&unicode(ClipboardFormatId::CF_DIBV5), &dib);
        let _ = decode_remote(&unicode(ClipboardFormatId::CF_DIBV5), &dib[..100]);
        let _ = decode_remote(&unicode(ClipboardFormatId::CF_DIBV5), &[0; 3]);
    }

    #[test]
    fn malformed_cf_html_is_an_error_not_a_panic() {
        let cases: [&[u8]; 4] = [
            b"",
            b"not html at all",
            b"Version:0.9\r\nStartHTML:999999\r\nEndHTML:1\r\nbroken",
            b"Version:9.9\r\nStartHTML:abc\r\n",
        ];
        for case in cases {
            assert!(
                decode_remote(&html_format(), case).is_err(),
                "{case:?} must be rejected"
            );
        }
    }

    #[test]
    fn malformed_unicode_text_is_an_error_not_a_panic() {
        // Empty, an odd number of bytes, and a lone high surrogate.
        for case in [&b""[..], b"\x01", b"\x3d\xd8"] {
            assert!(
                decode_remote(&unicode(ClipboardFormatId::CF_UNICODETEXT), case).is_err(),
                "{case:?} must be rejected"
            );
        }
        // A terminator alone is the empty text.
        assert!(matches!(
            decode_remote(&unicode(ClipboardFormatId::CF_UNICODETEXT), &[0, 0]),
            Ok(Some(Decoded::Text(text))) if text.is_empty()
        ));
    }
}
