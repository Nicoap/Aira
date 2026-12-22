//! Headless checks for automatic queue scrolling to the currently playing row in both the
//! compact Now Playing panel and the maximized Now Playing side pane. Uses Slint's testing
//! backend with the Skia software rasterizer and verifies real rendered positions.

use std::sync::Once;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem};
use slint::platform::WindowEvent;
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    VecModel,
};

const ITEMS: usize = 45;
const SURFACE: (u8, u8, u8) = (0x06, 0x05, 0x0F);
const COVER: f32 = 44.0;

static PLATFORM: Once = Once::new();

fn init_backend() {
    PLATFORM.call_once(|| {
        let backend = i_slint_backend_testing::TestingBackend::new(
            i_slint_backend_testing::TestingBackendOptions {
                mock_time: true,
                threading: true,
                renderer_name: Some("skia".into()),
            },
        );
        slint::platform::set_platform(Box::new(backend)).expect("install testing platform");
    });
}

fn cover_rgb(i: usize) -> (u8, u8, u8) {
    // Distinct saturated covers that cannot collide with the Graphite UI palette.
    let r = 30 + ((i * 5) % 200) as u8;
    let g = 60 + ((i * 11) % 170) as u8;
    let b = 40 + ((i * 7) % 190) as u8;
    (r, g, b)
}

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn queue_items() -> Vec<CardItem> {
    (0..ITEMS)
        .map(|i| {
            let (r, g, b) = cover_rgb(i);
            CardItem {
                id: format!("q-{i}").into(),
                title: format!("Queue track {i}").into(),
                subtitle: format!("Artist {i}").into(),
                artists: format!("Artist {i}").into(),
                cover: solid_image(r, g, b),
                is_round: false,
                liked: false,
                disliked: false,
            }
        })
        .collect()
}

fn items_with_order(order: &[usize]) -> Vec<CardItem> {
    let all = queue_items();
    order.iter().map(|&i| all[i].clone()).collect()
}

fn advance(ms: u64) {
    let steps = (ms / 16).max(1);
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis((ms / steps).max(1)));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

fn build_ui(maximized: bool, current_index: usize) -> AppWindow {
    init_backend();
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("search".into());
    ui.set_now_visible(true);
    ui.set_now_maximized(maximized);
    ui.set_now_track_id(format!("q-{current_index}").into());
    ui.set_now_title("Queue track".into());
    ui.set_now_subtitle("Artist".into());
    ui.set_now_cover(solid_image(0, 210, 255));
    ui.set_np_tab("queue".into());
    ui.set_queue_items(ModelRc::new(VecModel::from(queue_items())));
    ui.set_queue_current_index(current_index as i32);
    ui.set_queue_revision(1);
    ui.set_is_playing(true);
    ui.set_volume(0.48);
    ui.set_volume_popover_open(false);
    ui.set_background_image_enabled(false);
    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(1300.0, 818.0));
    advance(300);
    ui
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Px {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl Px {
    fn near(self, rgb: (u8, u8, u8), tol: i32) -> bool {
        self.a == 255
            && (self.r as i32 - rgb.0 as i32).abs() <= tol
            && (self.g as i32 - rgb.1 as i32).abs() <= tol
            && (self.b as i32 - rgb.2 as i32).abs() <= tol
    }
}

fn snapshot(ui: &AppWindow) -> (u32, u32, Vec<Px>) {
    let shot = ui.window().take_snapshot().expect("render snapshot");
    let (w, h) = (shot.width(), shot.height());
    let px = shot
        .as_slice()
        .iter()
        .map(|p| Px {
            r: p.r,
            g: p.g,
            b: p.b,
            a: p.a,
        })
        .collect();
    (w, h, px)
}

fn at(px: &[Px], w: u32, x: u32, y: u32) -> Px {
    px[(y * w + x) as usize]
}

/// Right-hand SidePane surface card bounds (Graphite surface #06050F) for the active panel.
fn pane_surface_bounds(px: &[Px], w: u32, h: u32, maximized: bool) -> (u32, u32, u32, u32) {
    let y_limit = if maximized { h } else { h - 84 };
    let x0 = w * 42 / 100;
    let mut bounds: Option<(u32, u32, u32, u32)> = None;
    // Require horizontal runs so stray dark text/shadow pixels are ignored.
    for y in 0..y_limit {
        let mut run_start: Option<u32> = None;
        for x in x0..w {
            let is_surface = at(px, w, x, y).near(SURFACE, 1);
            if is_surface {
                if run_start.is_none() {
                    run_start = Some(x);
                }
            } else if let Some(start) = run_start.take() {
                if x - start >= 40 {
                    bounds = Some(match bounds {
                        None => (start, x - 1, y, y),
                        Some((minx, maxx, miny, maxy)) => {
                            (minx.min(start), maxx.max(x - 1), miny.min(y), maxy.max(y))
                        }
                    });
                }
            }
        }
        if let Some(start) = run_start {
            if w - start >= 40 {
                bounds = Some(match bounds {
                    None => (start, w - 1, y, y),
                    Some((minx, maxx, miny, maxy)) => {
                        (minx.min(start), maxx.max(w - 1), miny.min(y), maxy.max(y))
                    }
                });
            }
        }
    }
    bounds.expect("SidePane surface card must be visible")
}

/// Rendered bounds of the currently playing row's darkened 44 dp cover inside the queue viewport.
fn current_cover_bounds(
    px: &[Px],
    w: u32,
    surface: (u32, u32, u32, u32),
    current_index: usize,
) -> Option<(u32, u32, u32, u32)> {
    let (r, g, b) = cover_rgb(current_index);
    // Current cover is covered by #000000A6 (alpha 166/255): base * (1 - 0.651).
    let keep = 1.0 - 166.0 / 255.0;
    let dark = (
        (r as f32 * keep).round() as u8,
        (g as f32 * keep).round() as u8,
        (b as f32 * keep).round() as u8,
    );
    let rows_top = surface.2 + 64 + 1 + 46;
    let rows_bottom = surface.3 + 1;
    let mut bounds: Option<(u32, u32, u32, u32)> = None;
    for y in rows_top..rows_bottom {
        let mut run_start: Option<u32> = None;
        for x in surface.0 + 1..surface.1 {
            let hit = at(px, w, x, y).near(dark, 4);
            if hit {
                if run_start.is_none() {
                    run_start = Some(x);
                }
            } else if let Some(start) = run_start.take() {
                if x - start >= 30 {
                    bounds = Some(match bounds {
                        None => (start, x - 1, y, y),
                        Some((minx, maxx, miny, maxy)) => {
                            (minx.min(start), maxx.max(x - 1), miny.min(y), maxy.max(y))
                        }
                    });
                }
            }
        }
        if let Some(start) = run_start {
            if surface.1 - start >= 30 {
                bounds = Some(match bounds {
                    None => (start, surface.1 - 1, y, y),
                    Some((minx, maxx, miny, maxy)) => (
                        minx.min(start),
                        maxx.max(surface.1 - 1),
                        miny.min(y),
                        maxy.max(y),
                    ),
                });
            }
        }
    }
    bounds
}

fn assert_current_visible_centered(
    ui: &AppWindow,
    maximized: bool,
    current_index: usize,
    context: &str,
) -> (u32, u32, u32, u32) {
    let (w, h, px) = snapshot(ui);
    let surface = pane_surface_bounds(&px, w, h, maximized);
    let rows_top = surface.2 + 64 + 1 + 46;
    let rows_bottom = surface.3 + 1;
    let Some(cover) = current_cover_bounds(&px, w, surface, current_index) else {
        panic!(
            "{context}: current row {current_index} cover not visible in viewport rows_top={rows_top} rows_bottom={rows_bottom} surface={surface:?}"
        );
    };
    let cover_h = cover.3 - cover.2 + 1;
    let cover_w = cover.1 - cover.0 + 1;
    assert!(
        (cover_h as f32 - COVER).abs() <= 2.0 && (cover_w as f32 - COVER).abs() <= 2.0,
        "{context}: current cover should render 44x44, got {cover_w}x{cover_h} at {cover:?}"
    );
    let cover_cy = (cover.2 + cover.3) as f32 / 2.0;
    let viewport_cy = (rows_top + rows_bottom) as f32 / 2.0;
    println!(
        "{context}: surface={surface:?} viewport y=[{rows_top},{rows_bottom}) cover={cover:?} center={cover_cy:.1} viewport_center={viewport_cy:.1}"
    );
    assert!(
        (cover_cy - viewport_cy).abs() <= 8.0,
        "{context}: current row {current_index} must be vertically centred in the queue viewport (cover center {cover_cy:.1} vs viewport {viewport_cy:.1})"
    );
    // Cover is horizontally at the row's 24 dp left padding.
    let cover_cx = (cover.0 + cover.1) as f32 / 2.0;
    let expected_cx = surface.0 as f32 + 24.0 + COVER / 2.0;
    assert!(
        (cover_cx - expected_cx).abs() <= 4.0,
        "{context}: current cover x center {cover_cx:.1} vs expected {expected_cx:.1}"
    );
    cover
}

#[test]
fn queue_auto_scroll_centers_current_row_compact_and_maximized() {
    // ---- Maximized Now Playing SidePane ----
    let ui = build_ui(true, 27);
    assert_current_visible_centered(&ui, true, 27, "maximized initial open");

    // Track change: next/prev/repeat moves the current row and scrolls to it.
    ui.set_now_track_id("q-5".into());
    ui.set_queue_current_index(5);
    ui.set_queue_revision(ui.get_queue_revision() + 1);
    advance(100);
    assert_current_visible_centered(&ui, true, 5, "maximized track change 5");

    ui.set_now_track_id("q-18".into());
    ui.set_queue_current_index(18);
    ui.set_queue_revision(ui.get_queue_revision() + 1);
    advance(100);
    assert_current_visible_centered(&ui, true, 18, "maximized track change 18");

    ui.set_now_track_id("q-40".into());
    ui.set_queue_current_index(40);
    ui.set_queue_revision(ui.get_queue_revision() + 1);
    advance(100);
    {
        // Near the end the list clamps at max scroll but the row must still be fully visible.
        let (w, h, px) = snapshot(&ui);
        let surface = pane_surface_bounds(&px, w, h, true);
        let cover = current_cover_bounds(&px, w, surface, 40)
            .expect("maximized: current row 40 must be visible near list end");
        let rows_top = surface.2 + 64 + 1 + 46;
        let rows_bottom = surface.3 + 1;
        assert!(
            cover.2 >= rows_top && cover.3 < rows_bottom,
            "row 40 cover {cover:?} inside viewport [{rows_top},{rows_bottom})"
        );
    }

    // Reorder / queue update: same track now lives at a new index; revision + index update
    // reproduce the host refresh and must scroll to the new position.
    let mut order: Vec<usize> = (0..ITEMS).collect();
    let moved = order.remove(40);
    order.insert(8, moved);
    ui.set_now_track_id("q-40".into());
    ui.set_queue_items(ModelRc::new(VecModel::from(items_with_order(&order))));
    ui.set_queue_current_index(8);
    ui.set_queue_revision(ui.get_queue_revision() + 1);
    advance(100);
    assert_current_visible_centered(&ui, true, 40, "maximized reorder to index 8");

    // Manual browsing: wheel-scrolling after the auto-scroll must not be yanked back while the
    // current track stays the same.
    let (w, h, px) = snapshot(&ui);
    let surface = pane_surface_bounds(&px, w, h, true);
    let rows_top = surface.2 + 64 + 1 + 46;
    let queue_x = surface.0 as f32 + 140.0;
    let queue_y = ((rows_top + surface.3) / 2) as f32;
    let before_cover =
        current_cover_bounds(&px, w, surface, 40).expect("current cover before wheel");
    let pos = LogicalPosition::new(queue_x, queue_y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    for _ in 0..4 {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: pos,
            delta_x: 0.0,
            delta_y: -120.0,
        });
        advance(20);
    }
    advance(200);
    let (w, h, after_px) = snapshot(&ui);
    let surface_after = pane_surface_bounds(&after_px, w, h, true);
    let after_cover = current_cover_bounds(&after_px, w, surface_after, 40);
    if let Some(after) = after_cover {
        assert!(
            after.2 != before_cover.2,
            "manual wheel scroll should move the visible queue content (before {before_cover:?}, after {after:?})"
        );
    } else {
        // Scrolled far enough that the current row is temporarily off-screen; that is valid
        // manual browsing and must stay put until the current track changes.
    }
    advance(200);
    let (_, _, settled_px) = snapshot(&ui);
    let settled = current_cover_bounds(&settled_px, w, surface_after, 40);
    assert_eq!(
        settled, after_cover,
        "browsing the queue manually must not snap back to the current row on its own"
    );

    // A real track change always scrolls back to the new current row.
    ui.set_queue_items(ModelRc::new(VecModel::from(queue_items())));
    ui.set_now_track_id("q-27".into());
    ui.set_queue_current_index(27);
    ui.set_queue_revision(ui.get_queue_revision() + 1);
    advance(100);
    assert_current_visible_centered(&ui, true, 27, "maximized track change after manual scroll");

    // Tab switch: changing current while on Lyrics and switching back to Queue re-centres.
    ui.set_np_tab("lyrics".into());
    advance(60);
    ui.set_now_track_id("q-12".into());
    ui.set_queue_current_index(12);
    ui.set_queue_revision(ui.get_queue_revision() + 1);
    advance(60);
    ui.set_np_tab("queue".into());
    advance(100);
    assert_current_visible_centered(&ui, true, 12, "maximized tab switch back to Queue");

    // ---- Compact Now Playing panel (right column) ----
    let compact = build_ui(false, 27);
    assert_current_visible_centered(&compact, false, 27, "compact initial open");

    compact.set_now_track_id("q-6".into());
    compact.set_queue_current_index(6);
    compact.set_queue_revision(compact.get_queue_revision() + 1);
    advance(100);
    assert_current_visible_centered(&compact, false, 6, "compact track change 6");

    compact.set_now_track_id("q-38".into());
    compact.set_queue_current_index(38);
    compact.set_queue_revision(compact.get_queue_revision() + 1);
    advance(100);
    {
        let (w, h, px) = snapshot(&compact);
        let surface = pane_surface_bounds(&px, w, h, false);
        let cover = current_cover_bounds(&px, w, surface, 38)
            .expect("compact: current row 38 must be visible");
        let rows_top = surface.2 + 64 + 1 + 46;
        let rows_bottom = surface.3 + 1;
        assert!(
            cover.2 >= rows_top && cover.3 < rows_bottom,
            "compact row 38 cover {cover:?} inside viewport [{rows_top},{rows_bottom})"
        );
    }

    // Compact tab switch + restore-style queue update.
    compact.set_np_tab("lyrics".into());
    advance(60);
    let mut order2: Vec<usize> = (0..ITEMS).collect();
    let moved2 = order2.remove(30);
    order2.insert(3, moved2);
    compact.set_queue_items(ModelRc::new(VecModel::from(items_with_order(&order2))));
    compact.set_now_track_id("q-30".into());
    compact.set_queue_current_index(3);
    compact.set_queue_revision(compact.get_queue_revision() + 1);
    advance(60);
    compact.set_np_tab("queue".into());
    advance(100);
    assert_current_visible_centered(&compact, false, 30, "compact restore/tab switch to Queue");
}
