//! Conversion of decoded RGBA images into gpui `RenderImage`s.

use std::sync::Arc;

use gpui::RenderImage;
use image::{Frame, RgbaImage};

/// gpui stores `RenderImage` frames as BGRA (its own asset loader swaps the
/// channels after decoding). Handing it RGBA as-is swaps red and blue on screen.
pub fn from_rgba(image: RgbaImage) -> Arc<RenderImage> {
    let (width, height) = image.dimensions();
    let mut buf = image.into_raw();
    rgba_to_bgra_in_place(&mut buf);
    let image = RgbaImage::from_raw(width, height, buf).expect("buffer size is unchanged");
    Arc::new(RenderImage::new(vec![Frame::new(image)]))
}

/// Runs on every browser frame, and `komet-ui` is unoptimized in dev builds:
/// a per-pixel `swap` cost ~270 ms for a 2560×1600 frame there, word-wise
/// masking ~9 ms.
fn rgba_to_bgra_in_place(buf: &mut [u8]) {
    // SAFETY: every bit pattern is a valid u32.
    let (head, words, tail) = unsafe { buf.align_to_mut::<u32>() };
    if !head.is_empty() || !tail.is_empty() {
        for px in buf.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        return;
    }
    let mut i = 0;
    while i < words.len() {
        // little-endian view: R in bits 0–7, B in bits 16–23
        let x = u32::from_le(words[i]);
        words[i] = ((x & 0xFF00_FF00) | ((x & 0xFF) << 16) | ((x >> 16) & 0xFF)).to_le();
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;

    #[test]
    fn red_rgba_pixel_is_stored_as_bgra() {
        let image = from_rgba(RgbaImage::from_pixel(1, 1, Rgba([255, 10, 0, 200])));
        assert_eq!(image.as_bytes(0), Some(&[0, 10, 255, 200][..]));
    }

    #[test]
    fn swap_matches_per_pixel_reference_aligned_or_not() {
        let src: Vec<u8> = (0..4 * 37).map(|i| (i * 7 % 251) as u8).collect();
        let mut expected = src.clone();
        for px in expected.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        let mut aligned = src.clone();
        rgba_to_bgra_in_place(&mut aligned);
        assert_eq!(aligned, expected);
        // offset by one byte to force the unaligned fallback
        let mut padded = vec![0u8];
        padded.extend_from_slice(&src);
        rgba_to_bgra_in_place(&mut padded[1..]);
        assert_eq!(&padded[1..], &expected[..]);
    }
}
