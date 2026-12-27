//! Headless regression checks for the large-queue performance work.
//!
//! The Queue tab used to eager-instantiate one full `QueueRow` (cover image, two marquee
//! texts, hover/touch/long-press timers, drag gesture) per queue entry inside the ScrollView.
//! A 650-track queue therefore created 650 rows and every scroll frame repainted the whole
//! tree. The queue now renders only the viewport window plus a small overscan, so:
//!   * the number of instantiated rows stays bounded while scrolling and jumping;
//!   * auto-scroll still brings the current track into view;
//!   * pointer drag-to-reorder still works on a large queue.
//!
//! Run with: `cargo test -p aira-ui --offline --test queue_virtualization -- --nocapture`

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Once;
use std::time::{Duration, Instant};

use aira_ui::{AppWindow, CardItem};
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    VecModel,
};

const TRACKS: usize = 650;
const MAX_RENDERED_ROWS: usize = 40;
const W: f32 = 1300.0;
const H: f32 = 818.0;
const SURFACE: (u8, u8, u8) = (0x06, 0x05, 0x0F);
const COVER: f32 = 44.0;
const ROW_H: f32 = 60.0;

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

fn queue_items(count: usize) -> Vec<CardItem> {
    (0..count)
        .map(|i| {
            let (r, g, b) = cover_rgb(i);
            CardItem {
                id: format!("q-{i}").into(),
                title: format!("Queue track {i}").into(),
                subtitle: format!("Artist {i} with a moderately long name").into(),
                artists: format!("Artist {i}").into(),
                cover: solid_image(r, g, b),
                is_round: false,
                liked: false,
                disliked: false,
            }
        })
        .collect()
}

fn advance(ms: u64) {
    let steps = (ms / 16).max(1);
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis((ms / steps).max(1)));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

fn build_ui(current_index: usize, created: &Rc<Cell<usize>>) -> AppWindow {
    init_backend();
    let ui = AppWindow::new().expect("create AppWindow");
    {
        let c = created.clone();
        ui.on_queue_row_created(move || c.set(c.get() + 1));
    }
    ui.set_active_page("search".into());
    ui.set_now_visible(true);
    ui.set_now_maximized(true);
    ui.set_now_track_id(format!("q-{current_index}").into());
    ui.set_now_title("Queue track".into());
    ui.set_now_subtitle("Artist".into());
    ui.set_now_cover(solid_image(0, 210, 255));
    ui.set_np_tab("lyrics".into());
    ui.set_is_playing(true);
    ui.set_volume(0.48);
    ui.set_volume_popover_open(false);
    ui.set_background_image_enabled(false);
    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(W, H));
    advance(300);
    ui
}

/// Titles of the currently instantiated queue rows (each QueueRow exposes accessible role
/// `list-item` + its title), in accessibility-tree order.
fn rendered_row_titles(ui: &AppWindow) -> Vec<String> {
    ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::ListItem)
        .find_all()
        .iter()
        .filter_map(|h| h.accessible_label().map(|l| l.to_string()))
        .collect()
}

#[derive(Clone, Copy)]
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

/// Right-hand SidePane surface card bounds (Graphite surface #06050F).
fn pane_surface_bounds(px: &[Px], w: u32, h: u32) -> (u32, u32, u32, u32) {
    let x0 = w * 42 / 100;
    let mut bounds: Option<(u32, u32, u32, u32)> = None;
    for y in 0..h {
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
        if let Some(start) = run_start.take() {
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

/// Rendered bounds of a row's darkened 44 dp cover (current-track overlay #000000A6).
fn current_cover_bounds(
    px: &[Px],
    w: u32,
    surface: (u32, u32, u32, u32),
    index: usize,
) -> Option<(u32, u32, u32, u32)> {
    let (r, g, b) = cover_rgb(index);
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
        if let Some(start) = run_start.take() {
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

fn pointer(ui: &AppWindow, kind: &str, x: f32, y: f32, button: PointerEventButton) {
    let position = LogicalPosition::new(x, y);
    match kind {
        "move" => ui
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position }),
        "down" => ui
            .window()
            .dispatch_event(WindowEvent::PointerPressed { position, button }),
        "up" => ui
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button }),
        _ => unreachable!(),
    }
}

#[test]
fn large_queue_renders_bounded_rows_scrolls_smoothly_autoscrolls_and_drags() {
    let created = Rc::new(Cell::new(0usize));
    let ui = build_ui(0, &created);
    // Measure switching to the queue in a running player, excluding window startup.
    let build_started = Instant::now();
    ui.set_np_tab("queue".into());
    ui.set_queue_items(ModelRc::new(VecModel::from(queue_items(TRACKS))));
    ui.set_queue_current_index(0);
    ui.set_queue_revision(1);
    advance(300);
    let open_ms = build_started.elapsed().as_secs_f64() * 1000.0;
    let titles = rendered_row_titles(&ui);
    let open_count = titles.len();
    let open_created = created.get();
    println!(
        "[queue-perf] open {TRACKS} tracks: {open_ms:.1} ms, instantiated rows: {open_created}, visible a11y rows: {open_count}"
    );
    assert!(
        titles.iter().any(|t| t == "Queue track 0"),
        "current track 0 must be visible on open: {titles:?}"
    );
    assert!(
        open_created >= open_count && open_created <= MAX_RENDERED_ROWS,
        "queue 650: only viewport+overscan rows may be instantiated (created {open_created}, visible {open_count}, limit {MAX_RENDERED_ROWS})"
    );
    assert!(
        open_count <= MAX_RENDERED_ROWS,
        "queue 650: visible accessible rows must stay bounded, got {open_count}"
    );

    // A title can be accessible even when the artist container has collapsed.
    // Change only the artist and require a visible change beside the first cover.
    let (width, height, before) = snapshot(&ui);
    let bounds = pane_surface_bounds(&before, width, height);
    let (_, right, top, bottom) = current_cover_bounds(&before, width, bounds, 0)
        .expect("first row cover");
    let model = ui.get_queue_items();
    let mut row = model.row_data(0).expect("first queue item");
    row.artists = "A noticeably different artist".into();
    model.set_row_data(0, row);
    advance(100);
    let (_, _, after) = snapshot(&ui);
    let mut changed = 0;
    for y in (top + bottom) / 2..=bottom {
        for x in right + 8..(right + 175).min(bounds.1) {
            let a = at(&before, width, x, y);
            let b = at(&after, width, x, y);
            if a.r.abs_diff(b.r) > 24 || a.g.abs_diff(b.g) > 24 || a.b.abs_diff(b.b) > 24 {
                changed += 1;
            }
        }
    }
    assert!(changed > 30, "artist must render below the title ({changed} changed pixels)");

    // Wheel-scroll across the queue and time the per-frame work.
    let (w, h, px) = snapshot(&ui);
    let surface = pane_surface_bounds(&px, w, h);
    let rows_top = surface.2 + 64 + 1 + 46;
    let queue_x = surface.0 as f32 + 140.0;
    let queue_y = ((rows_top + surface.3) / 2) as f32;
    pointer(&ui, "move", queue_x, queue_y, PointerEventButton::Left);
    let scroll_started = Instant::now();
    let mut peak_rows = open_count;
    let mut max_created_per_step = 0usize;
    const WHEEL_STEPS: usize = 24;
    for _ in 0..WHEEL_STEPS {
        let before = created.get();
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(queue_x, queue_y),
            delta_x: 0.0,
            delta_y: -120.0,
        });
        advance(16);
        max_created_per_step = max_created_per_step.max(created.get() - before);
        peak_rows = peak_rows.max(rendered_row_titles(&ui).len());
    }
    let scroll_ms = scroll_started.elapsed().as_secs_f64() * 1000.0;
    let titles_after_scroll = rendered_row_titles(&ui);
    let first_after = titles_after_scroll
        .iter()
        .filter_map(|t| t.strip_prefix("Queue track ")?.parse::<usize>().ok())
        .min();
    println!(
        "[queue-perf] {WHEEL_STEPS} wheel steps: {scroll_ms:.1} ms total ({:.2} ms/step), peak visible a11y rows: {peak_rows}, max rows created per wheel step: {max_created_per_step}, first rendered index after scroll: {first_after:?}",
        scroll_ms / WHEEL_STEPS as f64
    );
    assert!(
        peak_rows <= MAX_RENDERED_ROWS,
        "scrolling 650 tracks must keep rendered rows bounded, peak {peak_rows}"
    );
    assert!(
        max_created_per_step <= 6,
        "one 120 px wheel step must create only the entering rows, got {max_created_per_step}"
    );
    assert!(
        first_after.unwrap_or(0) > 0,
        "wheel scroll must move the virtual window: {titles_after_scroll:?}"
    );
    assert!(
        !titles_after_scroll.iter().any(|t| t == "Queue track 0"),
        "row 0 must be recycled once scrolled far away: {titles_after_scroll:?}"
    );

    // Track change to a far index: auto-scroll brings it into view centred and only its
    // neighbourhood stays instantiated.
    let jump_started = Instant::now();
    let created_before_jump = created.get();
    ui.set_now_track_id("q-500".into());
    ui.set_queue_current_index(500);
    ui.set_queue_revision(ui.get_queue_revision() + 1);
    advance(100);
    let jump_ms = jump_started.elapsed().as_secs_f64() * 1000.0;
    let jump_created = created.get() - created_before_jump;
    let titles_at_500 = rendered_row_titles(&ui);
    println!(
        "[queue-perf] auto-scroll to 500: {jump_ms:.1} ms, rows created by jump: {jump_created}, visible a11y rows: {}",
        titles_at_500.len()
    );
    assert!(
        titles_at_500.iter().any(|t| t == "Queue track 500"),
        "auto-scroll to track 500 must render the current row: {titles_at_500:?}"
    );
    assert!(
        jump_created <= MAX_RENDERED_ROWS && titles_at_500.len() <= MAX_RENDERED_ROWS,
        "auto-scroll to 500 must stay bounded, created {jump_created}, visible {}",
        titles_at_500.len()
    );
    {
        let (w, h, px) = snapshot(&ui);
        let surface = pane_surface_bounds(&px, w, h);
        let cover = current_cover_bounds(&px, w, surface, 500)
            .expect("current row 500 cover must be painted in the queue viewport");
        let cover_h = cover.3 - cover.2 + 1;
        let cover_w = cover.1 - cover.0 + 1;
        assert!(
            (cover_h as f32 - COVER).abs() <= 2.0 && (cover_w as f32 - COVER).abs() <= 2.0,
            "current cover should render 44x44, got {cover_w}x{cover_h} at {cover:?}"
        );
        let rows_bottom = surface.3 + 1;
        let cover_cy = (cover.2 + cover.3) as f32 / 2.0;
        let viewport_cy = (rows_top + rows_bottom) as f32 / 2.0;
        assert!(
            (cover_cy - viewport_cy).abs() <= 8.0,
            "row 500 must be centred in the viewport: cover center {cover_cy:.1} vs {viewport_cy:.1}"
        );
    }

    // Pointer drag-to-reorder on the large queue still reports the move and stays bounded.
    let moves: Rc<RefCell<Vec<(i32, i32)>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let c = moves.clone();
        ui.on_queue_move(move |from, to| c.borrow_mut().push((from, to)));
    }
    let (w, h, px) = snapshot(&ui);
    let surface = pane_surface_bounds(&px, w, h);
    let rows_top = surface.2 + 64 + 1 + 46;
    let rows_bottom = surface.3 + 1;
    let qx = surface.0 as f32 + 150.0;
    let center_y = (rows_top + rows_bottom) as f32 / 2.0;
    // Row 500 is centred; press in its title band and drag down one row height.
    pointer(&ui, "move", qx, center_y, PointerEventButton::Left);
    pointer(&ui, "down", qx, center_y, PointerEventButton::Left);
    advance(64);
    pointer(&ui, "move", qx, center_y + 12.0, PointerEventButton::Left);
    advance(32);
    pointer(&ui, "move", qx, center_y + ROW_H, PointerEventButton::Left);
    advance(32);
    let during_drag = rendered_row_titles(&ui).len();
    pointer(&ui, "up", qx, center_y + ROW_H, PointerEventButton::Left);
    advance(32);
    println!(
        "[queue-perf] drag on 650-track queue: moves={:?}, rows while dragging={during_drag}",
        moves.borrow()
    );
    assert!(
        !moves.borrow().is_empty(),
        "dragging a row in a 650-track queue must still reorder it"
    );
    assert_eq!(
        moves.borrow()[0].0,
        500,
        "drag must report the original queue index, got {:?}",
        moves.borrow()
    );
    assert!(
        during_drag <= MAX_RENDERED_ROWS,
        "dragging must not instantiate the whole queue: {during_drag}"
    );
    let after_drag_count = rendered_row_titles(&ui).len();
    assert!(after_drag_count <= MAX_RENDERED_ROWS);

    // Wall-clock guard: after virtualization opening 650 tracks and 24 wheel steps must be
    // far below the eager-build cost; generous margins keep the test machine-independent.
    assert!(
        open_ms < 2500.0,
        "opening a 650-track queue took {open_ms:.1} ms"
    );
    assert!(
        scroll_ms < 2500.0,
        "24 wheel scroll steps took {scroll_ms:.1} ms"
    );
}
