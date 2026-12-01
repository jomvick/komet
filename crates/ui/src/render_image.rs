//! Conversion of decoded RGBA images into gpui `RenderImage`s.

use std::sync::Arc;

use gpui::RenderImage;
use image::{Frame, RgbaImage};

/// gpui stores `RenderImage` frames as BGRA (its own asset loader swaps the
/// channels after decoding). Handing it RGBA as-is swaps red and blue on screen.
pub fn from_rgba(mut image: RgbaImage) -> Arc<RenderImage> {
    for pixel in image.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Arc::new(RenderImage::new(vec![Frame::new(image)]))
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
}
