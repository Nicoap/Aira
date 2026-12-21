//! Pure geometry for the custom app background (fit mode + size/zoom + X/Y offsets).
//!
//! The Slint `BackgroundPhoto` component mirrors these formulas so the live UI can react to
//! slider changes and window resizing without re-uploading or re-processing decoded frames.
//! Keeping the math here makes the behavior unit-testable independently of a Slint window.

use crate::settings::BackgroundFit;

/// Target rectangle for the background image in viewport pixels (logical units).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BackgroundRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

pub const BACKGROUND_SCALE_MIN: f32 = 0.5;
pub const BACKGROUND_SCALE_MAX: f32 = 3.0;
pub const BACKGROUND_OFFSET_MIN: f32 = -1.0;
pub const BACKGROUND_OFFSET_MAX: f32 = 1.0;
/// Tile mode draws an 8x8 grid; the cell is clamped so the grid always covers the viewport.
pub const TILE_GRID: f32 = 8.0;

fn sanitize(
    viewport_width: f32,
    viewport_height: f32,
    image_aspect: f32,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
) -> (f32, f32, f32, f32, f32, f32) {
    let vw = if viewport_width.is_finite() {
        viewport_width.max(0.0)
    } else {
        0.0
    };
    let vh = if viewport_height.is_finite() {
        viewport_height.max(0.0)
    } else {
        0.0
    };
    let aspect = if image_aspect.is_finite() && image_aspect > 0.01 {
        image_aspect
    } else {
        16.0 / 9.0
    };
    let scale = if scale.is_finite() {
        scale.clamp(BACKGROUND_SCALE_MIN, BACKGROUND_SCALE_MAX)
    } else {
        1.0
    };
    let ox = if offset_x.is_finite() {
        offset_x.clamp(BACKGROUND_OFFSET_MIN, BACKGROUND_OFFSET_MAX)
    } else {
        0.0
    };
    let oy = if offset_y.is_finite() {
        offset_y.clamp(BACKGROUND_OFFSET_MIN, BACKGROUND_OFFSET_MAX)
    } else {
        0.0
    };
    (vw, vh, aspect, scale, ox, oy)
}

fn contain_size(vw: f32, vh: f32, aspect: f32) -> (f32, f32) {
    let viewport_wider = vw > vh * aspect;
    if viewport_wider {
        (vh * aspect, vh)
    } else {
        (vw, vw / aspect)
    }
}

fn cover_size(vw: f32, vh: f32, aspect: f32) -> (f32, f32) {
    let viewport_wider = vw > vh * aspect;
    if viewport_wider {
        (vw, vw / aspect)
    } else {
        (vh * aspect, vh)
    }
}

/// Cell size for `BackgroundFit::Tile` (mirrors the Slint `tile-w` / `tile-h` properties).
/// The cell keeps the image aspect ratio and is clamped so an 8x8 grid (with phase offset up
/// to half a cell) always covers the viewport even for very narrow images or 50% size.
pub fn background_tile_cell(
    viewport_width: f32,
    viewport_height: f32,
    image_aspect: f32,
    scale: f32,
) -> (f32, f32) {
    let (vw, vh, aspect, scale, _, _) = sanitize(
        viewport_width,
        viewport_height,
        image_aspect,
        scale,
        0.0,
        0.0,
    );
    let (contain_w, _) = contain_size(vw, vh, aspect);
    // Worst-case phase (offset -1) leaves 6.5 cells of coverage across the 8-tile grid.
    let min_w_for_grid = (vw / (TILE_GRID - 1.5)).max((vh * aspect) / (TILE_GRID - 1.5));
    let cell_w = (contain_w * scale).max(min_w_for_grid);
    let cell_h = if aspect > 0.0 { cell_w / aspect } else { 0.0 };
    (cell_w, cell_h)
}

/// Compute the drawn image rectangle for `cover` / `contain` (tile returns the grid cell rect).
///
/// * `image_aspect` is `width / height` of the decoded frame.
/// * `fit` selects cover, contain or tile geometry.
/// * `scale` is relative to the selected fit (1.0 = unzoomed fit).
/// * `offset_x` / `offset_y` in `-1..=1` pan within the available slack: `+1` aligns the
///   image's left/top edge with the viewport's left/top edge, `-1` aligns the right/bottom
///   edges, and `0` centers the image.
pub fn background_rect(
    viewport_width: f32,
    viewport_height: f32,
    image_aspect: f32,
    fit: BackgroundFit,
    scale: f32,
    offset_x: f32,
    offset_y: f32,
) -> BackgroundRect {
    let (vw, vh, aspect, scale, ox, oy) = sanitize(
        viewport_width,
        viewport_height,
        image_aspect,
        scale,
        offset_x,
        offset_y,
    );
    let (base_w, base_h) = match fit {
        BackgroundFit::Contain => contain_size(vw, vh, aspect),
        BackgroundFit::Cover => cover_size(vw, vh, aspect),
        BackgroundFit::Tile => (0.0, 0.0),
    };
    let (width, height) = if fit == BackgroundFit::Tile {
        background_tile_cell(vw, vh, aspect, scale)
    } else {
        (base_w * scale, base_h * scale)
    };
    let x = (vw - width) / 2.0 + ((width - vw) * ox) / 2.0;
    let y = (vh - height) / 2.0 + ((height - vh) * oy) / 2.0;
    BackgroundRect {
        x,
        y,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) {
        assert!((a - b).abs() < 0.05, "expected {b}, got {a}");
    }

    fn rect(
        vw: f32,
        vh: f32,
        aspect: f32,
        fit: BackgroundFit,
        scale: f32,
        ox: f32,
        oy: f32,
    ) -> BackgroundRect {
        background_rect(vw, vh, aspect, fit, scale, ox, oy)
    }

    #[test]
    fn default_cover_fit_preserves_aspect_and_crops_the_overflow_axis() {
        // 16:9 image in a 16:10 viewport -> height matches, width overflows equally on both sides.
        let r = rect(
            1280.0,
            800.0,
            16.0 / 9.0,
            BackgroundFit::Cover,
            1.0,
            0.0,
            0.0,
        );
        approx(r.height, 800.0);
        approx(r.width, 800.0 * 16.0 / 9.0);
        approx(r.x, (1280.0 - r.width) / 2.0);
        approx(r.y, 0.0);

        // Tall image in a wide viewport -> width matches, height overflows vertically.
        let r = rect(1280.0, 800.0, 1.0, BackgroundFit::Cover, 1.0, 0.0, 0.0);
        approx(r.width, 1280.0);
        approx(r.height, 1280.0);
        approx(r.x, 0.0);
        approx(r.y, (800.0 - 1280.0) / 2.0);
    }

    #[test]
    fn contain_fit_letterboxes_inside_the_viewport_without_cropping() {
        let r = rect(
            1280.0,
            800.0,
            16.0 / 9.0,
            BackgroundFit::Contain,
            1.0,
            0.0,
            0.0,
        );
        approx(r.width, 1280.0);
        approx(r.height, 720.0);
        approx(r.x, 0.0);
        approx(r.y, 40.0);

        // Tall image in a wide viewport: height matches, pillarboxed horizontally.
        let r = rect(1280.0, 800.0, 1.0, BackgroundFit::Contain, 1.0, 0.0, 0.0);
        approx(r.width, 800.0);
        approx(r.height, 800.0);
        approx(r.x, 240.0);
        approx(r.y, 0.0);

        // Offsets slide a contained image inside its slack without leaving the viewport.
        let r = rect(
            1280.0,
            800.0,
            16.0 / 9.0,
            BackgroundFit::Contain,
            1.0,
            -1.0,
            -1.0,
        );
        approx(r.x, 0.0);
        approx(r.y, 80.0);
        let r = rect(
            1280.0,
            800.0,
            16.0 / 9.0,
            BackgroundFit::Contain,
            1.0,
            1.0,
            1.0,
        );
        approx(r.x, 0.0);
        approx(r.y, 0.0);
    }

    #[test]
    fn tile_cell_keeps_aspect_and_grid_always_covers_viewport() {
        for aspect in [0.25f32, 0.5625, 1.0, 16.0 / 9.0, 3.0] {
            for scale in [0.5f32, 1.0, 2.0] {
                let (cw, ch) = background_tile_cell(1280.0, 800.0, aspect, scale);
                approx(cw / ch, aspect);
                // 8 cells with phase offset up to half a cell still cover both axes.
                assert!(
                    cw * (TILE_GRID - 1.5) >= 1280.0 - 0.05,
                    "aspect {aspect} scale {scale}: {cw}"
                );
                assert!(
                    ch * (TILE_GRID - 1.5) >= 800.0 - 0.05,
                    "aspect {aspect} scale {scale}: {ch}"
                );
            }
        }
        // Normal image at 100% uses contain-fit size as the tile cell.
        let (cw, ch) = background_tile_cell(1280.0, 800.0, 16.0 / 9.0, 1.0);
        approx(cw, 1280.0);
        approx(ch, 720.0);
    }

    #[test]
    fn offsets_align_edges_without_leaving_gaps_when_zoomed() {
        let (vw, vh) = (1280.0, 800.0);
        let aspect = 16.0 / 9.0;
        for fit in [BackgroundFit::Cover, BackgroundFit::Contain] {
            for scale in [1.0f32, 1.5, 2.0, 3.0] {
                let r = rect(vw, vh, aspect, fit, scale, 1.0, 1.0);
                approx(r.x, 0.0);
                approx(r.y, 0.0);
                let r = rect(vw, vh, aspect, fit, scale, -1.0, -1.0);
                approx(r.x, vw - r.width);
                approx(r.y, vh - r.height);
                // Centered at zero offset.
                let r = rect(vw, vh, aspect, fit, scale, 0.0, 0.0);
                approx(r.x, (vw - r.width) / 2.0);
                approx(r.y, (vh - r.height) / 2.0);
            }
        }
    }

    #[test]
    fn smaller_scale_moves_inside_viewport_without_escaping_it() {
        let r = rect(1000.0, 500.0, 2.0, BackgroundFit::Cover, 0.5, 1.0, -1.0);
        approx(r.width, 500.0);
        approx(r.height, 250.0);
        approx(r.x, 0.0);
        approx(r.y, 500.0 - r.height);
    }

    #[test]
    fn zoom_scales_both_axes_and_invalid_values_fall_back_safely() {
        let base = rect(1000.0, 500.0, 2.0, BackgroundFit::Cover, 1.0, 0.0, 0.0);
        let zoomed = rect(1000.0, 500.0, 2.0, BackgroundFit::Cover, 2.0, 0.0, 0.0);
        approx(zoomed.width, base.width * 2.0);
        approx(zoomed.height, base.height * 2.0);

        let fallback = rect(
            1000.0,
            500.0,
            f32::NAN,
            BackgroundFit::Cover,
            f32::NAN,
            f32::NAN,
            f32::NAN,
        );
        let expected = rect(
            1000.0,
            500.0,
            16.0 / 9.0,
            BackgroundFit::Cover,
            1.0,
            0.0,
            0.0,
        );
        assert_eq!(fallback, expected);
        // Out-of-range values are clamped like persisted settings.
        assert_eq!(
            rect(1000.0, 500.0, 2.0, BackgroundFit::Cover, 99.0, 5.0, -5.0),
            rect(1000.0, 500.0, 2.0, BackgroundFit::Cover, 3.0, 1.0, -1.0)
        );
    }
}
