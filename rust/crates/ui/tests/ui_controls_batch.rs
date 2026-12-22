//! Headless pixel/layout checks for the user UI batch:
//! - radio dots (ThemeOptionRow) and checkbox ticks (DialogCheckBox) centered inside their rings;
//! - detail pages keep a fixed top navigation bar with Back visible after scrolling;
//! - background size/offset transforms animate smoothly via Slint layout animation (live drag path).
//!
//! Uses Slint's testing backend with the Skia software rasterizer. Set `AIRA_BATCH_DUMP=<dir>`
//! to export PNG snapshots for visual evidence.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem, CheckOption, DialogOption};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, Model, ModelRc, Rgba8Pixel,
    SharedPixelBuffer, VecModel,
};

type Px = (u8, u8, u8, u8);

fn init_backend() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");
}

fn snapshot(ui: &AppWindow) -> (u32, u32, Vec<Rgba8Pixel>) {
    let shot = ui.window().take_snapshot().expect("render snapshot");
    (shot.width(), shot.height(), shot.as_slice().to_vec())
}

fn at(px: &[Rgba8Pixel], w: u32, x: u32, y: u32) -> Px {
    let p = &px[(y * w + x) as usize];
    (p.r, p.g, p.b, p.a)
}

fn is_primary(c: Px) -> bool {
    // Accent pink (#FDC5E2), not plain white text (#F2F2F2): green must be clearly below blue/red.
    c.0 > 215 && c.1 > 150 && c.1 < 228 && c.2 > 185 && c.2 > c.1 + 8
}

fn is_dark_ink(c: Px) -> bool {
    c.0 < 95 && c.1 < 95 && c.2 < 115
}

fn region_diff(
    w: u32,
    a: &[Rgba8Pixel],
    b: &[Rgba8Pixel],
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> usize {
    let mut changed = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * w + x) as usize;
            if a[i].r != b[i].r || a[i].g != b[i].g || a[i].b != b[i].b || a[i].a != b[i].a {
                changed += 1;
            }
        }
    }
    changed
}

fn is_red(c: Px) -> bool {
    c.0 > c.2 + 45 && c.0 > 55
}

fn is_blue(c: Px) -> bool {
    c.2 > c.0 + 45 && c.2 > 55
}

fn bright(c: Px, min_luma: u32) -> bool {
    let l = (c.0 as u32 * 2126 + c.1 as u32 * 7152 + c.2 as u32 * 722) / 10000;
    l >= min_luma
}

fn solid_image(w: u32, h: u32, f: impl Fn(u32, u32) -> Px) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let c = f(x, y);
            buf.make_mut_slice()[(y * w + x) as usize] = Rgba8Pixel {
                r: c.0,
                g: c.1,
                b: c.2,
                a: 255,
            };
        }
    }
    Image::from_rgba8(buf)
}

fn dump(ui: &AppWindow, name: &str) {
    let Ok(dir) = std::env::var("AIRA_BATCH_DUMP") else {
        return;
    };
    let (w, h, px) = snapshot(ui);
    let _ = fs::create_dir_all(&dir);
    let path = PathBuf::from(dir).join(name);
    let _ = write_png(&path, w, h, &px);
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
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

fn write_png(path: &Path, w: u32, h: u32, px: &[Rgba8Pixel]) -> std::io::Result<()> {
    let mut raw = Vec::with_capacity((h as usize) * (1 + (w as usize) * 4));
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = &px[(y * w + x) as usize];
            raw.extend_from_slice(&[p.r, p.g, p.b, p.a]);
        }
    }
    let mut z = vec![0x78, 0x01];
    let mut i = 0;
    while i < raw.len() {
        let end = (i + 65535).min(raw.len());
        let block = &raw[i..end];
        let last = end == raw.len();
        z.push(if last { 1 } else { 0 });
        z.extend_from_slice(&(block.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
        z.extend_from_slice(block);
        i = end;
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &z);
    png_chunk(&mut out, b"IEND", &[]);
    fs::write(path, out)
}

fn send_click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
}

#[test]
fn selection_controls_centered_detail_nav_sticky_and_background_animates() {
    init_backend();
    let ui = AppWindow::new().expect("create AppWindow");
    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    ui.set_show_onboarding(false);
    ui.set_show_login(false);
    ui.set_dlg_visible(false);
    ui.set_active_page("home".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(350));

    // ---------------------------------------------------------------- radio dot centering
    // Theme presets moved to the dedicated Theme Studio page; ThemeOptionRow is still the
    // shared option row rendered by the select dialog (language, playlist order, ...).
    ui.set_dlg_kind("select".into());
    ui.set_dlg_section("test-select".into());
    ui.set_dlg_title("Theme".into());
    ui.set_dlg_message("".into());
    ui.set_dlg_selected("graphite".into());
    ui.set_dlg_confirm_label("OK".into());
    ui.set_dlg_dismiss_label("Cancel".into());
    ui.set_dlg_options(ModelRc::new(VecModel::from(vec![
        DialogOption {
            label: "Graphite".into(),
            value: "graphite".into(),
        },
        DialogOption {
            label: "Midnight".into(),
            value: "midnight".into(),
        },
    ])));
    ui.set_dlg_visible(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(260));
    dump(&ui, "select_dialog_radio.png");
    let (w, h, px) = snapshot(&ui);
    assert_eq!((w, h), (1280, 780));
    // The selected ThemeOptionRow draws a 10x10 primary dot inside its 20x20 primary radio
    // ring. Locate the ring + dot in the dialog's left option column and verify the primary
    // pixels form a ~20x20 ring whose centroid is the exact centre of its bounding box
    // (a centred dot inside a centred ring is symmetric both ways).
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (u32::MAX, u32::MAX, 0u32, 0u32);
    let mut sx = 0.0f64;
    let mut sy = 0.0f64;
    let mut n = 0.0f64;
    for y in 60..720u32 {
        for x in 400..620u32 {
            let c = at(&px, w, x, y);
            if is_primary(c) {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                sx += x as f64;
                sy += y as f64;
                n += 1.0;
            }
        }
    }
    assert!(n > 40.0, "selected radio dot pixels missing (n={n})");
    let (bw, bh) = (max_x - min_x + 1, max_y - min_y + 1);
    assert!(
        (19..=21).contains(&bw) && (19..=21).contains(&bh),
        "selected radio ring must be 20x20, got {bw}x{bh}"
    );
    let cx = sx / n;
    let cy = sy / n;
    let box_cx = (min_x + max_x) as f64 / 2.0;
    let box_cy = (min_y + max_y) as f64 / 2.0;
    assert!(
        (cx - box_cx).abs() <= 0.8 && (cy - box_cy).abs() <= 0.8,
        "radio dot is off-center: centroid=({cx:.2},{cy:.2}) bbox center=({box_cx:.2},{box_cy:.2})"
    );
    ui.set_dlg_visible(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));

    // ------------------------------------------------------------- checkbox tick centering
    ui.set_dlg_kind("chips".into());
    ui.set_dlg_title("Жанры".into());
    ui.set_dlg_message("".into());
    ui.set_dlg_confirm_label("OK".into());
    ui.set_dlg_dismiss_label("Отмена".into());
    ui.set_dlg_check_options(ModelRc::new(VecModel::from(vec![
        CheckOption {
            label: "В дороге".into(),
            value: "road".into(),
            checked: true,
        },
        CheckOption {
            label: "Вечеринка".into(),
            value: "party".into(),
            checked: false,
        },
    ])));
    ui.set_dlg_visible(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(260));
    dump(&ui, "chips_checkbox.png");
    let (w, _, px) = snapshot(&ui);
    // Locate the filled primary checkbox (18x18) in the dialog's left column.
    let (mut bx0, mut by0, mut bx1, mut by1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for y in 140..690u32 {
        for x in 420..455u32 {
            if is_primary(at(&px, w, x, y)) {
                bx0 = bx0.min(x);
                by0 = by0.min(y);
                bx1 = bx1.max(x);
                by1 = by1.max(y);
            }
        }
    }
    assert!(
        bx1 > bx0 && by1 > by0 && bx1 - bx0 >= 14 && by1 - by0 >= 14,
        "checked checkbox box not found: bbox=({bx0},{by0})..({bx1},{by1})"
    );
    let box_cx = (bx0 + bx1) as f64 / 2.0;
    let box_cy = (by0 + by1) as f64 / 2.0;
    let (mut tx, mut ty, mut tn) = (0.0f64, 0.0f64, 0.0f64);
    for y in (by0 + 3)..=(by1.saturating_sub(3)) {
        for x in (bx0 + 3)..=(bx1.saturating_sub(3)) {
            let c = at(&px, w, x, y);
            if is_dark_ink(c) {
                tx += x as f64;
                ty += y as f64;
                tn += 1.0;
            }
        }
    }
    assert!(tn > 10.0, "checkbox checkmark ink missing (n={tn})");
    let tick_cx = tx / tn;
    let tick_cy = ty / tn;
    assert!(
        (tick_cx - box_cx).abs() <= 0.9 && (tick_cy - box_cy).abs() <= 0.9,
        "checkbox tick off-center: tick=({tick_cx:.2},{tick_cy:.2}), box center=({box_cx:.2},{box_cy:.2})"
    );
    ui.set_dlg_visible(false);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(160));

    // ----------------------------------------------------------------- detail sticky top nav
    let tracks: Vec<CardItem> = (0..24)
        .map(|i| CardItem {
            id: format!("t{i}").into(),
            title: format!("Album track number {i}").into(),
            subtitle: "Artist".into(),
            artists: "Artist".into(),
            cover: Image::default(),
            is_round: false,
            liked: false,
            disliked: false,
        })
        .collect();
    ui.set_detail_tracks(ModelRc::new(VecModel::from(tracks)));
    ui.set_detail_kind("album".into());
    ui.set_detail_title("A Very Long Album Title That Overflows The Navigation Bar".into());
    ui.set_detail_subtitle("Artist".into());
    ui.set_detail_description("Description text for the album page.".into());
    ui.set_detail_cover(solid_image(32, 32, |_, _| (40, 120, 200, 255)));
    ui.set_active_page("detail".into());
    // Repeating Slint timers advance one tick per mock_elapsed_time call; let the 16 ms page
    // fade timer finish its 0 -> 1 opacity ramp.
    for _ in 0..16 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    }

    let back_bright = |px: &[Rgba8Pixel], w: u32| -> usize {
        let mut n = 0;
        for y in 14..50u32 {
            for x in 88..130u32 {
                if bright(at(px, w, x, y), 130) {
                    n += 1;
                }
            }
        }
        n
    };
    let title_bright = |px: &[Rgba8Pixel], w: u32| -> usize {
        let mut n = 0;
        for y in 18..46u32 {
            for x in 150..900u32 {
                if bright(at(px, w, x, y), 120) {
                    n += 1;
                }
            }
        }
        n
    };
    let (w, _, top) = snapshot(&ui);
    dump(&ui, "detail_top.png");
    let parts_before = ui.get_detail_tracks().row_count();
    assert_eq!(parts_before, 24);
    let top_back = back_bright(&top, w);
    let top_title = title_bright(&top, w);
    assert!(
        top_back > 15,
        "back button missing at top (pixels={top_back})"
    );
    assert!(
        top_title < 40,
        "navigation title should be hidden over the hero at rest (pixels={top_title})"
    );

    // Scroll the detail content far down; the fixed nav bar must stay.
    for _ in 0..4 {
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(640.0, 360.0),
            delta_x: 0.0,
            delta_y: -240.0,
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(90));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(220));
    let (w, _, scrolled) = snapshot(&ui);
    dump(&ui, "detail_scrolled.png");
    let scrolled_back = back_bright(&scrolled, w);
    let scrolled_title = title_bright(&scrolled, w);
    assert!(
        scrolled_back > 15,
        "back button scrolled away with detail content (pixels={scrolled_back})"
    );
    assert!(
        scrolled_title > 120,
        "detail nav title did not appear after scrolling (pixels={scrolled_title})"
    );
    // Content region must actually have scrolled (different pixels mid-page).
    let mut changed = 0;
    for y in 200..500u32 {
        for x in 150..1100u32 {
            if at(&top, w, x, y) != at(&scrolled, w, x, y) {
                changed += 1;
            }
        }
    }
    assert!(
        changed > 20_000,
        "detail content did not scroll (changed={changed})"
    );
    // Clicking the fixed back button after scrolling still triggers nav-back.
    let back_hits = Rc::new(RefCell::new(0u32));
    {
        let hits = back_hits.clone();
        ui.on_nav_back(move || *hits.borrow_mut() += 1);
    }
    send_click(&ui, 108.0, 32.0);
    assert!(
        *back_hits.borrow() >= 1,
        "fixed detail back button is not clickable after scrolling"
    );

    // --------------------------------------------------- background transform live smoothing
    // Unknown page name leaves the content host empty/transparent over the custom background.
    ui.set_active_page("blank".into());
    // 64x32 synthetic photo: left 25% red, rest blue (aspect 2.0).
    ui.set_background_image(solid_image(64, 32, |x, _| {
        if x < 16 {
            (255, 40, 40, 255)
        } else {
            (40, 80, 255, 255)
        }
    }));
    ui.set_background_image_aspect(2.0);
    ui.set_background_fit("cover".into());
    ui.set_background_scale(1.0);
    ui.set_background_offset_x(0.0);
    ui.set_background_offset_y(0.0);
    ui.set_background_image_opacity(1.0);
    ui.set_background_opacity(1.0);
    ui.set_background_image_enabled(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(220));
    dump(&ui, "background_before.png");
    // At offset-x=0 the 2:1 cover photo is 1560 px wide starting at x=-140: red ends at x=250.
    // Sample a row clear of settings text on the right side (x=320, y=620).
    let probe = |px: &[Rgba8Pixel], w: u32| at(px, w, 320, 620);
    let (w, _, before) = snapshot(&ui);
    let p_before = probe(&before, w);
    assert!(
        is_blue(p_before),
        "background blue probe wrong before move: {p_before:?}"
    );

    // Host live callback path for BackgroundPhoto: property update mid-drag, with a short
    // Slint property animation interpolating the transform between pointer ticks.
    ui.set_background_offset_x(1.0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(28));
    let (_, _, mid) = snapshot(&ui);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(220));
    let (w, _, after) = snapshot(&ui);
    let p_after = probe(&after, w);
    dump(&ui, "background_after.png");
    assert!(
        is_red(p_after),
        "background offset did not update live (probe={p_after:?})"
    );
    let d_before_mid = region_diff(w, &before, &mid, 240, 600, 400, 640);
    let d_mid_after = region_diff(w, &mid, &after, 240, 600, 400, 640);
    let d_before_after = region_diff(w, &before, &after, 240, 600, 400, 640);
    assert!(
        d_before_mid > 80 && d_mid_after > 80 && d_before_after > 150,
        "background transform should interpolate smoothly instead of snapping in one frame \
         (before->mid={d_before_mid}, mid->after={d_mid_after}, before->after={d_before_after})"
    );
}
