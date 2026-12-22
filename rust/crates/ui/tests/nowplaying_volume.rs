//! Headless layout + interaction checks for the maximized Now Playing bottom padding and the new
//! vertical volume popover. Uses Slint's testing backend with the Skia software rasterizer.
//!
//! Set `AIRA_VOLUME_LAYOUT_DUMP=<dir>` to export rendered PNG evidence frames.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    VecModel, Weak,
};

const SURFACE: (u8, u8, u8) = (0x06, 0x05, 0x0F);
const COVER: (u8, u8, u8) = (0, 210, 255);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Px {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn queue() -> Vec<CardItem> {
    (0..8)
        .map(|i| CardItem {
            id: format!("q-{i}").into(),
            title: format!("Long queue track title {i} that must stay inside the right SidePane")
                .into(),
            subtitle: "Long artist name, second artist, third artist".into(),
            artists: "Long Artist Name".into(),
            cover: solid_image(220, 180, 40),
            is_round: false,
            liked: i == 0,
            disliked: false,
        })
        .collect()
}

static PLATFORM: Once = Once::new();

fn build_ui(w: f32, h: f32) -> AppWindow {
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

    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("search".into());
    ui.set_now_visible(true);
    ui.set_now_maximized(true);
    ui.set_now_track_id("track-volume".into());
    ui.set_now_title("Midnight City".into());
    ui.set_now_subtitle("M83".into());
    ui.set_now_artist("M83".into());
    ui.set_now_album("Hurry Up, We're Dreaming".into());
    ui.set_now_album_id("album-1".into());
    ui.set_now_author("M83".into());
    ui.set_now_author_subs("1 234 567 subscribers".into());
    ui.set_now_upload_date("2011-10-18".into());
    ui.set_now_view_count("123 456 789".into());
    ui.set_now_like_count("9 876".into());
    ui.set_now_dislike_count("12".into());
    ui.set_now_description("Description".into());
    ui.set_now_info_description("Info".into());
    ui.set_now_cover(solid_image(COVER.0, COVER.1, COVER.2));
    ui.set_np_tab("queue".into());
    ui.set_queue_items(ModelRc::new(VecModel::from(queue())));
    ui.set_is_playing(true);
    ui.set_position(42.0);
    ui.set_position_text("1:23".into());
    ui.set_duration_text("4:56".into());
    ui.set_volume(0.48);
    ui.set_volume_popover_open(false);
    ui.set_background_image_enabled(false);

    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(w, h));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(250));
    ui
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

fn color_bounds(
    px: &[Px],
    w: u32,
    h: u32,
    color: (u8, u8, u8),
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
) -> Option<(u32, u32, u32, u32)> {
    let mut bounds: Option<(u32, u32, u32, u32)> = None;
    for y in y0..y1.min(h) {
        for x in x0..x1.min(w) {
            let p = at(px, w, x, y);
            if p.a == 255 && (p.r, p.g, p.b) == color {
                bounds = Some(match bounds {
                    None => (x, x, y, y),
                    Some((minx, maxx, miny, maxy)) => {
                        (minx.min(x), maxx.max(x), miny.min(y), maxy.max(y))
                    }
                });
            }
        }
    }
    bounds
}

fn send_click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(15));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(15));
}

fn dump_dir() -> Option<PathBuf> {
    std::env::var_os("AIRA_VOLUME_LAYOUT_DUMP").map(PathBuf::from)
}

fn dump(ui: &AppWindow, file_name: &str) {
    let Some(dir) = dump_dir() else { return };
    fs::create_dir_all(&dir).expect("create dump dir");
    let (w, h, px) = snapshot(ui);
    write_png(&dir.join(file_name), w, h, &px).expect("write snapshot png");
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn write_png(path: &Path, w: u32, h: u32, px: &[Px]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity(((w as usize) * 4 + 1) * h as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = px[(y * w + x) as usize];
            raw.extend_from_slice(&[p.r, p.g, p.b, p.a]);
        }
    }
    let mut zlib = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        zlib.push(if last { 1 } else { 0 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = Vec::new();
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &zlib);
    png_chunk(&mut out, b"IEND", &[]);
    fs::write(path, out)
}

/// Geometry of the maximized Now Playing panel at two user resolutions: bottom padding keeps
/// track info away from the window edge, artwork stays a contained square, and the 0.85/1.15
/// split is unchanged. Also checks the vertical pill popover design pixels.
#[test]
fn now_playing_volume_layout_and_popover() {
    // Slint's testing backend is thread-affine, so all scenarios run sequentially in this one test
    // thread, matching the single-test files used by the other UI layout checks.
    check_maximized_layout_and_popover_design();
    volume_popover_drag_wheel_mute_buttons_dismiss_and_shortcuts();
    mini_player_bar_reuses_vertical_volume_popover();
}

fn check_maximized_layout_and_popover_design() {
    for (w, h) in [(1300.0f32, 818.0f32), (2018.0f32, 1063.0f32)] {
        let ui = build_ui(w, h);
        let tag = format!("{}x{}", w as u32, h as u32);
        dump(&ui, &format!("np_{tag}_closed.png"));
        let (sw, sh, px) = snapshot(&ui);
        assert_eq!((sw, sh), (w as u32, h as u32));

        // Right SidePane card ends at the Kotlin 32 dp bottom padding instead of the window edge.
        let (rx0, rx1, ry0, ry1) = color_bounds(&px, sw, sh, SURFACE, 200, sw, 64, sh)
            .expect("right SidePane surface card must be visible");
        let right_left = rx0;
        let right_right = rx1 + 1;
        let content_w = w - 80.0 - 56.0;
        let expected_right = content_w * 0.575;
        let expected_right_x = 40.0 + content_w * 0.425 + 56.0;
        println!(
            "[{tag}] pane x=[{right_left},{right_right}) y=[{ry0},{}) expected x={expected_right_x:.1} w={expected_right:.1}",
            ry1 + 1
        );
        assert!(
            (right_right - right_left) as f32 - expected_right <= 3.0
                && (right_left as f32 - expected_right_x).abs() <= 3.0
        );
        assert_eq!(ry0, 64, "body starts under the 64dp header");
        assert_eq!(
            ry1 + 1,
            sh - 32,
            "right pane must stop 32 px above the bottom edge at {tag}"
        );

        // Artwork stays a contained square inside the left column.
        let (ax0, ax1, ay0, ay1) = color_bounds(&px, sw, sh, COVER, 0, right_left - 56, 0, sh)
            .expect("cover must be visible");
        let aw = ax1 - ax0 + 1;
        let ah = ay1 - ay0 + 1;
        println!("[{tag}] artwork x=[{ax0},{ax1}] y=[{ay0},{ay1}] size={aw}x{ah}");
        assert!(aw.abs_diff(ah) <= 2, "artwork must stay square at {tag}");
        assert!(
            ax0 >= 40 && ax1 < right_left - 56,
            "artwork stays in left column at {tag}"
        );
        assert!(
            ay0 >= 64 && ay1 < sh - 32,
            "artwork stays above bottom padding at {tag}"
        );

        // Track info/actions block below artwork has room and never touches the bottom 32 px.
        let info_block_h = (sh - 32) - (ay1 + 1);
        assert!(
            info_block_h >= 200,
            "track info + controls below artwork need breathing room at {tag}: got {info_block_h}px"
        );
        let bottom_strip_white = color_bounds(
            &px,
            sw,
            sh,
            (0xF2, 0xF2, 0xF2),
            0,
            right_left - 56,
            sh - 32,
            sh,
        );
        assert!(
            bottom_strip_white.is_none(),
            "left player controls must leave the 32 px bottom padding empty at {tag}: {bottom_strip_white:?}"
        );

        // No horizontal volume slider remains: before opening, the vertical popover is absent.
        // The popover fill/thumb now uses Theme.primary (Graphite #FDC5E2) instead of hardcoded
        // white, so count primary pixels strictly inside the 44x164 pill track box (other primary
        // controls elsewhere in the player must not mask a closed popover).
        let pill_top = (h - 282.0) as u32;
        let mut closed_pill_px = 0u32;
        for y in pill_top..pill_top + 164 {
            for x in 36u32..82 {
                let p = at(&px, sw, x, y);
                if (p.r as i32 - 0xFD).abs() <= 6
                    && (p.g as i32 - 0xC5).abs() <= 6
                    && (p.b as i32 - 0xE2).abs() <= 6
                {
                    closed_pill_px += 1;
                }
            }
        }
        assert!(
            closed_pill_px < 500,
            "closed volume popover must not paint its accent pill at {tag}: {closed_pill_px} primary px inside pill box"
        );

        // Compact volume button opens the anchored vertical popover.
        let trigger_x = 40.0 + 19.0;
        let trigger_y = h - 32.0 - 19.0;
        send_click(&ui, trigger_x, trigger_y);
        assert!(
            ui.get_volume_popover_open(),
            "volume trigger must open popover at {tag}"
        );
        dump(&ui, &format!("np_{tag}_volume_open.png"));
        let (ow, oh, opx) = snapshot(&ui);
        assert_eq!((ow, oh), (sw, sh));

        // Popover geometry: x=9, y=H-282, 100x204. Track x=37..81, y=H-282..H-118.
        let pop_y = (h - 282.0) as u32;
        let fill = color_bounds(
            &opx,
            ow,
            oh,
            (0xFD, 0xC5, 0xE2),
            (9 - 8).max(0) as u32,
            120,
            pop_y - 8,
            oh - 60,
        )
        .expect("accent (Theme.primary) pill fill + thumb must be visible in the open popover");
        let fill_h = (fill.3 - fill.2 + 1) as f32;
        println!("[{tag}] volume pill accent bounds (x0,x1,y0,y1)={fill:?} h={fill_h}");
        // 48% of 164 px track = ~78.7 px fill, plus half thumb overhang (~5 px) at the top.
        let expected_fill = 164.0 * 0.48;
        assert!(
            (fill_h - (expected_fill + 5.0)).abs() <= 8.0,
            "accent fill height must track 48% volume at {tag}: got {fill_h}, expected ~{expected_fill}",
        );
        assert!(
            fill.1 - fill.0 + 1 >= 44,
            "pill fill/thumb must span the 44 px track (or its 52 px thumb) at {tag}: {:?}",
            fill
        );
        assert!(
            (fill.3 as f32 - (h - 118.0)).abs() <= 3.0,
            "pill bottom must stay anchored 118 px above the window bottom at {tag}: {:?}",
            fill
        );

        // Round theme-surface buttons beneath the pill: 28 px circles at y=H-105..H-77,
        // x=13..41 / 45..73 / 77..105 (background Theme.surface #06050F, not hardcoded dark grey).
        let btn_y = (h - 282.0 + 176.0 + 14.0) as u32;
        let btn_left = at(&opx, ow, 18, btn_y);
        let bg_left = at(&opx, ow, 4, btn_y);
        println!("[{tag}] round button pixel={btn_left:?} background={bg_left:?}");
        assert!(
            btn_left.a == 255
                && (btn_left.r != bg_left.r || btn_left.b != bg_left.b)
                && (btn_left.r as i32 - 0x06).abs() <= 3
                && (btn_left.g as i32 - 0x05).abs() <= 3
                && (btn_left.b as i32 - 0x0F).abs() <= 3,
            "round button must use Theme.surface and be distinct from panel background at {tag}: {btn_left:?} vs {bg_left:?}"
        );

        // Highest volume grows the accent fill upward.
        ui.set_volume(0.90);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
        let (_, _, hpx) = snapshot(&ui);
        let high = color_bounds(&hpx, ow, oh, (0xFD, 0xC5, 0xE2), 0, 120, pop_y - 8, oh - 60)
            .expect("accent pill at 90% volume");
        println!("[{tag}] 90% pill top={} vs 48% top={}", high.2, fill.2);
        assert!(
            high.2 + 35 < fill.2,
            "raising volume from 48% to 90% must move the accent fill top up substantially at {tag}: {} -> {}",
            fill.2,
            high.2
        );
        assert!(
            high.3 <= fill.3 + 2,
            "bottom of fill stays anchored at bottom at {tag}"
        );
    }
}

fn volume_popover_drag_wheel_mute_buttons_dismiss_and_shortcuts() {
    let (w, h) = (1300.0f32, 818.0f32);
    let ui = build_ui(w, h);
    let events: Rc<RefCell<Vec<f32>>> = Rc::new(RefCell::new(Vec::new()));
    let weak: Weak<AppWindow> = ui.as_weak();
    let ev = events.clone();
    ui.on_set_volume(move |v| {
        ev.borrow_mut().push(v);
        if let Some(ui) = weak.upgrade() {
            ui.set_volume(v);
        }
    });
    let shortcuts: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let sc = shortcuts.clone();
    ui.on_shortcut(move |name| sc.borrow_mut().push(name.to_string()));

    let last = || *events.borrow().last().unwrap_or(&-1.0);
    let trigger = (59.0f32, h - 51.0f32);
    let pop_y = h - 282.0; // 536
    let track_center = (59.0f32, pop_y + 82.0);
    let btn_y = pop_y + 176.0 + 14.0; // 726

    // Open popover from the compact volume button.
    send_click(&ui, trigger.0, trigger.1);
    assert!(
        ui.get_volume_popover_open(),
        "click on volume trigger opens popover"
    );

    // Wheel over the vertical pill: one notch up/down adjusts volume by 5%, clamped.
    let pos = LogicalPosition::new(track_center.0, track_center.1);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: pos,
        delta_x: 0.0,
        delta_y: -120.0,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(
        (last() - 0.53).abs() < 0.011,
        "wheel up over pill must raise volume 0.48 -> 0.53, got {}",
        last()
    );
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: pos,
        delta_x: 0.0,
        delta_y: 120.0,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(
        (last() - 0.48).abs() < 0.011,
        "wheel down over pill must lower volume 0.53 -> 0.48, got {}",
        last()
    );
    assert!(
        ui.get_volume_popover_open(),
        "wheel must not dismiss the popover"
    );

    // Direct drag on the pill: press near centre, drag toward the top, then toward the bottom.
    let drag_start = LogicalPosition::new(track_center.0, pop_y + 82.0);
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: drag_start,
    });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: drag_start,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(10));
    let drag_top = LogicalPosition::new(track_center.0, pop_y + 20.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: drag_top });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let top_val = last();
    println!("drag top value = {top_val}");
    assert!(
        (top_val - (1.0 - 20.0 / 164.0)).abs() < 0.03,
        "drag toward top of pill must map to ~88%, got {top_val}"
    );
    let drag_bottom = LogicalPosition::new(track_center.0, pop_y + 152.0);
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: drag_bottom,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    let bottom_val = last();
    println!("drag bottom value = {bottom_val}");
    assert!(
        (bottom_val - (1.0 - 152.0 / 164.0)).abs() < 0.03,
        "drag toward bottom of pill must map to ~7%, got {bottom_val}"
    );
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: drag_bottom,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(10));
    assert!(
        ui.get_volume_popover_open(),
        "dragging inside popover keeps it open"
    );

    // Restore 0.48 through a click at the middle of the pill.
    send_click(&ui, track_center.0, track_center.1);
    assert!(
        (last() - 0.5).abs() < 0.03,
        "click at pill middle must set ~50%, got {}",
        last()
    );
    ui.set_volume(0.48);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(10));

    // Round buttons beneath: volume down -> mute -> unmute restore -> volume up.
    send_click(&ui, 27.0, btn_y); // down
    assert!(
        (last() - 0.43).abs() < 0.011,
        "round down button lowers volume: {}",
        last()
    );
    send_click(&ui, 91.0, btn_y); // up (back to 0.48)
    assert!(
        (last() - 0.48).abs() < 0.011,
        "round up button raises volume: {}",
        last()
    );
    send_click(&ui, 59.0, btn_y); // mute
    assert_eq!(last(), 0.0, "mute button sends volume 0");
    assert!(ui.get_volume() <= 0.001, "host volume reflects mute");
    assert!(ui.get_volume_popover_open(), "mute keeps popover open");
    send_click(&ui, 59.0, btn_y); // unmute restores last audible level
    assert!(
        (last() - 0.48).abs() < 0.011,
        "second press restores last audible volume 0.48, got {}",
        last()
    );

    // Outside click dismisses and never changes volume / triggers underlying controls.
    let before = events.borrow().len();
    send_click(&ui, 640.0, 300.0);
    assert!(
        !ui.get_volume_popover_open(),
        "click outside closes volume popover"
    );
    assert_eq!(
        events.borrow().len(),
        before,
        "outside dismiss must not adjust volume"
    );
    assert!((ui.get_volume() - 0.48).abs() < 0.011);

    // Esc dismisses.
    send_click(&ui, trigger.0, trigger.1);
    assert!(ui.get_volume_popover_open());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(10));
    assert!(!ui.get_volume_popover_open(), "Esc closes volume popover");

    // Keyboard volume shortcuts keep firing (closed and while the popover is open).
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::UpArrow.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::DownArrow.into(),
    });
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "m".into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: "M".into() });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(10));
    assert_eq!(
        &shortcuts.borrow()[..],
        &["volume-up", "volume-down", "mute", "mute"],
        "volume keyboard shortcuts must remain mapped"
    );

    // Wheel over the closed trigger also adjusts real volume without opening the popover.
    let tpos = LogicalPosition::new(trigger.0, trigger.1);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: tpos });
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: tpos,
        delta_x: 0.0,
        delta_y: -120.0,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(
        (last() - 0.53).abs() < 0.011,
        "wheel over volume trigger raises volume and keeps shortcuts/popover state clean, got {}",
        last()
    );
    assert!(
        !ui.get_volume_popover_open(),
        "wheel over trigger does not open popover"
    );

    // Closing the maximized panel resets the popover state.
    send_click(&ui, trigger.0, trigger.1);
    assert!(ui.get_volume_popover_open());
    ui.set_now_maximized(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    assert!(
        !ui.get_volume_popover_open(),
        "leaving maximized Now Playing closes volume popover"
    );
}

fn mini_player_bar_reuses_vertical_volume_popover() {
    let (w, h) = (1280.0f32, 780.0f32);
    let ui = build_ui(w, h);
    ui.set_now_visible(false);
    ui.set_now_maximized(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    dump(&ui, "mini_bar_closed.png");

    let events: Rc<RefCell<Vec<f32>>> = Rc::new(RefCell::new(Vec::new()));
    let weak: Weak<AppWindow> = ui.as_weak();
    let ev = events.clone();
    ui.on_set_volume(move |v| {
        ev.borrow_mut().push(v);
        if let Some(ui) = weak.upgrade() {
            ui.set_volume(v);
        }
    });
    let last = || *events.borrow().last().unwrap_or(&-1.0);

    // Compact volume button in the MiniPlayerBar right zone (center x = W - 72, y = H - 42).
    let trigger = (w - 72.0, h - 42.0);
    send_click(&ui, trigger.0, trigger.1);
    assert!(
        ui.get_mini_volume_open(),
        "MiniPlayerBar volume trigger opens vertical popover"
    );
    dump(&ui, "mini_bar_volume_open.png");

    let (sw, sh, px) = snapshot(&ui);
    assert_eq!((sw, sh), (w as u32, h as u32));
    // Popover x = W-122, y = H-298, 100x204; pill x = W-94..W-50, y = H-298..H-134.
    let pop_y = (h - 298.0) as u32;
    let white = color_bounds(
        &px,
        sw,
        sh,
        (0xFD, 0xC5, 0xE2),
        (w - 110.0) as u32,
        w as u32 - 30,
        pop_y - 8,
        h as u32 - 90,
    )
    .expect("vertical pill accent fill (Theme.primary) must be visible above the MiniPlayerBar");
    let expected_top = pop_y as f32 + 164.0 * (1.0 - 0.48);
    println!("mini bar popover pill accent bounds={white:?}, expected fill top={expected_top:.1}");
    assert!(
        (white.2 as f32 - expected_top).abs() <= 12.0,
        "MiniPlayerBar popover pill must reflect 48% volume near y={expected_top:.1}, got {:?}",
        white
    );
    let pill_center = (w - 72.0) as u32;
    assert!(
        white.0 <= pill_center && white.1 >= pill_center,
        "pill must be horizontally centred above the bar trigger at x={pill_center}: {:?}",
        white
    );

    // Click/drag + mute work identically through the shared component.
    let drag = LogicalPosition::new(trigger.0, pop_y as f32 + 30.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: drag });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: drag,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(15));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: drag,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(15));
    let expected_drag = 1.0 - 30.0 / 164.0;
    assert!(
        (last() - expected_drag).abs() < 0.04,
        "click near top of MiniPlayerBar popover pill must set ~{expected_drag:.2}, got {}",
        last()
    );
    // Mute button center: popover x + 50 = W-72, y = pop_y + 190.
    send_click(&ui, w - 72.0, pop_y as f32 + 190.0);
    assert_eq!(last(), 0.0, "mute button in MiniPlayerBar popover sends 0");
    send_click(&ui, w - 72.0, pop_y as f32 + 190.0);
    assert!(
        (last() - expected_drag).abs() < 0.04,
        "unmute restores last audible volume, got {}",
        last()
    );

    // Outside click / Esc dismiss this popover too.
    send_click(&ui, 200.0, 200.0);
    assert!(
        !ui.get_mini_volume_open(),
        "outside click closes MiniPlayerBar volume popover"
    );
    send_click(&ui, trigger.0, trigger.1);
    assert!(ui.get_mini_volume_open());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(10));
    assert!(
        !ui.get_mini_volume_open(),
        "Esc closes MiniPlayerBar volume popover"
    );

    // Tune button still opens the Sound & remix FX popover, staying mutually exclusive.
    send_click(&ui, trigger.0, trigger.1);
    assert!(ui.get_mini_volume_open());
    ui.set_show_speed_sheet(true);
    ui.set_mini_volume_open(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    assert!(!ui.get_mini_volume_open() && ui.get_show_speed_sheet());
    ui.set_show_speed_sheet(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
    send_click(&ui, w - 16.0 - 18.0, h - 42.0);
    assert!(
        ui.get_show_speed_sheet(),
        "tune button still opens FX popover"
    );
    assert!(
        !ui.get_mini_volume_open(),
        "FX popover and volume popover stay mutually exclusive"
    );
}
