//! The sharer's cursor picture during remote control (docs/decisions/remote-cursor.md): made into a
//! PNG on the sharer's side, and checked on the controller's side by our own decoder before any
//! shell's decoder sees it. Lives here with the other pictures this crate decodes under limits.

use std::io::Cursor;

use image::{ImageFormat, ImageReader, Limits};
use omni_types::{OmniError, OmniResult};

/// A cursor picture larger than this on either side is not a cursor.
pub const CURSOR_SIDE_MAX: u32 = 256;

/// BGRA rows (packed, with alpha) → PNG.
pub fn encode_cursor_png(bgra: &[u8], width: u32, height: u32) -> OmniResult<Vec<u8>> {
    if width == 0 || height == 0 || width > CURSOR_SIDE_MAX || height > CURSOR_SIDE_MAX {
        return Err(OmniError::InvalidInput(format!("a {width}x{height} picture is not a cursor")));
    }
    if bgra.len() != (width * height * 4) as usize {
        return Err(OmniError::InvalidInput("cursor pixels do not match the size".into()));
    }
    let mut rgba = bgra.to_vec();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let picture = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| OmniError::InvalidInput("cursor pixels do not match the size".into()))?;
    let mut png = Vec::new();
    picture
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|error| OmniError::Internal(format!("cursor png: {error}")))?;
    Ok(png)
}

/// Whether `png` is a PNG of cursor size that decodes whole.
pub fn cursor_png_is_sound(png: &[u8]) -> bool {
    let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(CURSOR_SIDE_MAX);
    limits.max_image_height = Some(CURSOR_SIDE_MAX);
    limits.max_alloc = Some(4 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().is_ok_and(|picture| picture.width() > 0 && picture.height() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_picture_round_trips_and_only_cursor_sizes_pass() {
        // 2×2: opaque black, transparent, white, half-transparent red (BGRA).
        let bgra = [0, 0, 0, 255, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 128];
        let png = encode_cursor_png(&bgra, 2, 2).unwrap();
        assert!(cursor_png_is_sound(&png));
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(1, 1).0, [255, 0, 0, 128], "BGRA became RGBA, alpha kept");

        // Negative: not a PNG; a picture larger than any cursor; pixels that do not fit the size.
        assert!(!cursor_png_is_sound(b"\x89PNG but not"));
        let wide = image::RgbaImage::new(300, 2);
        let mut wide_png = Vec::new();
        wide.write_to(&mut Cursor::new(&mut wide_png), ImageFormat::Png).unwrap();
        assert!(!cursor_png_is_sound(&wide_png));
        assert!(encode_cursor_png(&[0; 300 * 2 * 4], 300, 2).is_err());
        assert!(encode_cursor_png(&bgra[..12], 2, 2).is_err());
    }
}
