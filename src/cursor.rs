//! Load the real pointer shape from the system Xcursor theme and produce the
//! domain type the RDP layer can send.
//!
//! No third-party artwork is copied into the repository: the Adwaita pointer
//! bitmaps are CC-BY-SA-3.0 / LGPL-3, which does not satisfy the license
//! policy in AGENTS.md. At startup the `left_ptr` of the installed theme is
//! read, images up to 32x32 are parsed, and Xcursor's premultiplied alpha is
//! converted back to the straight alpha required by the RDP 32bpp XOR mask.

use ironrdp::server::RGBAPointer;

use crate::error::{Error, Result};

const XCURSOR_MAGIC: [u8; 4] = *b"Xcur";
const XCURSOR_IMAGE_TYPE: u32 = 0xfffd_0002;
const XCURSOR_VERSION: u32 = 0x0001_0000;
const MAX_RDP_POINTER: u16 = 32;

/// The pointer shape is sent exactly once; hotspot and size come entirely
/// from the system theme.
pub fn system_arrow() -> Result<RGBAPointer> {
    let (theme, path) = cursor_path()?;
    let bytes = std::fs::read(&path).map_err(|err| Error::System {
        operation: "read system cursor theme",
        detail: format!("cannot read {}: {err}", path.display()),
    })?;

    let image = select_image(&bytes, &path)?;
    // Xcursor stores rows top-down, but the RDP TS_COLORPOINTERATTRIBUTE
    // expects the XOR/AND masks bottom-up (MS-RDPBCGR 2.2.9.1.1.4.4);
    // GNOME Remote Desktop applies the same vertical flip before sending
    // (height-1-y in grd-rdp-cursor-renderer.c). The hotspot is relative to
    // the top-left corner of the logical image and is unchanged by the row
    // flip.
    let mut data = image.pixels;
    straighten_alpha(&mut data);
    flip_rows_bottom_up(&mut data, image.width, image.height);

    tracing::info!(
        theme,
        path = %path.display(),
        size = image.width,
        hotspot_x = image.hot_x,
        hotspot_y = image.hot_y,
        "loaded system pointer"
    );

    Ok(RGBAPointer {
        cache_index: 0,
        width: image.width,
        height: image.height,
        hot_x: image.hot_x,
        hot_y: image.hot_y,
        data,
    })
}

#[derive(Debug)]
struct CursorImage {
    width: u16,
    height: u16,
    hot_x: u16,
    hot_y: u16,
    /// On little-endian Xcursor stores pixels as B,G,R,A, which is exactly
    /// the byte order of the RDP 32bpp XOR mask.
    pixels: Vec<u8>,
}

fn cursor_path() -> Result<(String, std::path::PathBuf)> {
    let theme = std::env::var("XCURSOR_THEME")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Adwaita".to_string());
    let name = format!("{theme}/cursors/left_ptr");
    let mut candidates = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(std::path::PathBuf::from(home).join(".icons").join(&name));
    }
    candidates.push(std::path::PathBuf::from("/usr/share/icons").join(&name));

    for candidate in &candidates {
        if candidate.is_file() {
            return Ok((theme, candidate.clone()));
        }
    }
    let tried = candidates
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::System {
        operation: "locate system cursor theme",
        detail: format!("no left_ptr cursor found in {tried}; install an Xcursor theme or set XCURSOR_THEME to an installed theme"),
    })
}

fn select_image(bytes: &[u8], path: &std::path::Path) -> Result<CursorImage> {
    let header_size = u32_at(bytes, 4, path)? as usize;
    if bytes.get(..4) != Some(XCURSOR_MAGIC.as_slice()) {
        return Err(corrupt(path, "bad Xcursor magic"));
    }
    if u32_at(bytes, 8, path)? != XCURSOR_VERSION {
        return Err(corrupt(path, "unsupported Xcursor version"));
    }
    if header_size < 16 {
        return Err(corrupt(path, "Xcursor header is too small"));
    }
    let entries = u32_at(bytes, 12, path)? as usize;
    let table_end = header_size
        .checked_add(
            entries
                .checked_mul(12)
                .ok_or_else(|| corrupt(path, "Xcursor table overflow"))?,
        )
        .ok_or_else(|| corrupt(path, "Xcursor table overflow"))?;
    if table_end > bytes.len() {
        return Err(corrupt(path, "Xcursor table is truncated"));
    }

    let mut best: Option<CursorImage> = None;
    for index in 0..entries {
        let entry = header_size + index * 12;
        if u32_at(bytes, entry, path)? != XCURSOR_IMAGE_TYPE {
            continue;
        }
        let nominal = u32_at(bytes, entry + 4, path)?;
        let position = u32_at(bytes, entry + 8, path)? as usize;
        if nominal == 0 || nominal > u32::from(MAX_RDP_POINTER) || position == 0 {
            continue;
        }
        let image = parse_image(bytes, position, path)?;
        if best
            .as_ref()
            .is_none_or(|current| image.width > current.width)
        {
            best = Some(image);
        }
    }
    best.ok_or_else(|| {
        Error::System {
            operation: "parse system cursor theme",
            detail: format!(
                "{} has no standard cursor image of at most {MAX_RDP_POINTER}px; install a conventional Xcursor theme",
                path.display()
            ),
        }
    })
}

fn parse_image(bytes: &[u8], position: usize, path: &std::path::Path) -> Result<CursorImage> {
    let header_size = u32_at(bytes, position, path)? as usize;
    if header_size < 36 {
        return Err(corrupt(path, "Xcursor image header is too small"));
    }
    let width = u32_at(bytes, position + 16, path)?;
    let height = u32_at(bytes, position + 20, path)?;
    let hot_x = u32_at(bytes, position + 24, path)?;
    let hot_y = u32_at(bytes, position + 28, path)?;
    if width == 0
        || width != height
        || width > u32::from(MAX_RDP_POINTER)
        || hot_x >= width
        || hot_y >= height
    {
        return Err(corrupt(path, "invalid Xcursor image geometry or hotspot"));
    }
    let pixels_start = position
        .checked_add(header_size)
        .ok_or_else(|| corrupt(path, "Xcursor image offset overflow"))?;
    let pixels_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| corrupt(path, "Xcursor image size overflow"))?;
    let pixels_end = pixels_start
        .checked_add(pixels_len)
        .ok_or_else(|| corrupt(path, "Xcursor image offset overflow"))?;
    let pixels = bytes
        .get(pixels_start..pixels_end)
        .ok_or_else(|| corrupt(path, "Xcursor image pixels are truncated"))?
        .to_vec();

    Ok(CursorImage {
        width: width as u16,
        height: height as u16,
        hot_x: hot_x as u16,
        hot_y: hot_y as u16,
        pixels,
    })
}

/// Xcursor stores premultiplied alpha; the RDP 32bpp XOR mask wants straight
/// RGB + alpha.
fn straighten_alpha(pixels: &mut [u8]) {
    for pixel in pixels.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        if alpha == 0 {
            pixel[0..3].fill(0);
        } else if alpha != 255 {
            for channel in &mut pixel[0..3] {
                *channel = (u32::from(*channel) * 255 / alpha).min(255) as u8;
            }
        }
    }
}

/// Flip top-down BGRA pixels into the bottom-up row order RDP requires.
fn flip_rows_bottom_up(pixels: &mut [u8], width: u16, height: u16) {
    let stride = usize::from(width) * 4;
    let height = usize::from(height);
    for row in 0..height / 2 {
        let top = row * stride;
        let bottom = (height - 1 - row) * stride;
        let (upper, lower) = pixels.split_at_mut(bottom);
        upper[top..top + stride].swap_with_slice(&mut lower[..stride]);
    }
}

fn u32_at(bytes: &[u8], offset: usize, path: &std::path::Path) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| corrupt(path, "Xcursor file is truncated"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn corrupt(path: &std::path::Path, detail: &str) -> Error {
    Error::System {
        operation: "parse system cursor theme",
        detail: format!("{}: {detail}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiplied_white_is_straightened() {
        let mut pixels = [64, 64, 64, 64, 255, 255, 255, 255, 0, 0, 0, 0];
        straighten_alpha(&mut pixels);
        assert_eq!(pixels, [255, 255, 255, 64, 255, 255, 255, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn malformed_xcursor_is_rejected_explicitly() {
        let path = std::path::Path::new("/nonexistent/cursor");
        let error = select_image(b"BAD", path).expect_err("bad header must fail");
        assert!(error.to_string().contains("parse system cursor theme"));
    }

    #[test]
    fn standard_cursor_header_offsets_are_read_correctly() {
        // Minimal Xcursor: one TOC entry, a 30x30 image, hotspot (3,1).
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"Xcur");
        bytes.extend_from_slice(&16u32.to_le_bytes()); // header size
        bytes.extend_from_slice(&XCURSOR_VERSION.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes()); // one TOC entry
        bytes.extend_from_slice(&XCURSOR_IMAGE_TYPE.to_le_bytes());
        bytes.extend_from_slice(&30u32.to_le_bytes()); // nominal size
        bytes.extend_from_slice(&28u32.to_le_bytes()); // image position
        for value in [
            36u32, // image header size
            XCURSOR_IMAGE_TYPE,
            30, // subtype
            XCURSOR_VERSION,
            30, // width
            30, // height
            3,  // hotspot x
            1,  // hotspot y
            0,  // delay
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.resize(28 + 36 + 30 * 30 * 4, 0);
        // Mark the first pixel of each row with its row number to verify the
        // layout after the row-order flip.
        let mut image = select_image(&bytes, std::path::Path::new("synthetic"))
            .expect("synthetic cursor should parse");
        for row in 0..30u16 {
            for col in 0..30u16 {
                let pixel = (usize::from(row) * 30 + usize::from(col)) * 4;
                image.pixels[pixel] = row as u8;
            }
        }
        flip_rows_bottom_up(&mut image.pixels, image.width, image.height);
        assert_eq!(
            image.pixels[0], 29,
            "bottom-up order must put last row first"
        );
        let mid = (15 * 30 + 5) * 4;
        assert_eq!(image.pixels[mid], 14);
        let last = (29 * 30 + 0) * 4;
        assert_eq!(image.pixels[last], 0);
        assert_eq!(image.pixels.len(), 30 * 30 * 4);
    }

    #[test]
    fn row_flip_keeps_odd_row_counts_centered() {
        let mut pixels = vec![0u8; 3 * 2 * 4];
        for row in 0..3u16 {
            for col in 0..2u16 {
                let pixel = (usize::from(row) * 2 + usize::from(col)) * 4;
                pixels[pixel] = row as u8;
            }
        }
        flip_rows_bottom_up(&mut pixels, 2, 3);
        assert_eq!(pixels[0], 2);
        assert_eq!(pixels[2 * 4], 1);
        assert_eq!(pixels[2 * 2 * 4], 0);
    }
}
