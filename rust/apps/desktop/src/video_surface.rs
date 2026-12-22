//! Frame upload bridge for inline video playback.
//!
//! Kotlin's desktop player draws libVLC frames on a Compose canvas (`VlcVideoFrameSurface` ->
//! `VlcVideoFrame`), so video respects layout/clipping/z-order and Slint controls stay on top.
//! The Rust port follows the same model: `MpvPlayer::new_video_rendered` decodes via libmpv's
//! software render API and this module converts each RGBA frame into a Slint `Image` that the
//! video slots in `app.slint` draw with `image-fit: contain`.

use aira_player::VideoFrame;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

/// Convert one RGBA video frame into a Slint image. Returns an empty image for malformed /
/// zero-sized frames so the UI keeps showing the black slot instead of panicking.
pub fn frame_to_image(frame: &VideoFrame) -> Image {
    let width = frame.width as usize;
    let height = frame.height as usize;
    let Some(len) = width.checked_mul(height).and_then(|px| px.checked_mul(4)) else {
        return Image::default();
    };
    if width == 0 || height == 0 || frame.rgba.len() < len {
        return Image::default();
    }
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &frame.rgba[..len],
        frame.width,
        frame.height,
    );
    Image::from_rgba8(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_frame_is_ignored() {
        let empty = VideoFrame {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
        let _ = frame_to_image(&empty);
        let short = VideoFrame {
            width: 4,
            height: 4,
            rgba: vec![255; 8],
        };
        let _ = frame_to_image(&short);
    }

    #[test]
    fn rgba_frame_converts_to_an_image() {
        let frame = VideoFrame {
            width: 2,
            height: 2,
            rgba: [
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ]
            .repeat(1)
            .to_vec(),
        };
        let image = frame_to_image(&frame);
        assert_eq!(image.size().width, 2);
        assert_eq!(image.size().height, 2);
    }
}
