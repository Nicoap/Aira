//! Headless clipping/shadow checks for FilterChip / RemixChip strips.
//!
//! The horizontal strips are ScrollViews clipped to their row height. Chips must not draw a drop
//! shadow (it was sliced off at the clip edge) and their pill border / pressed grow state must
//! stay clear of the strip's top/bottom clip bounds. Uses Slint's testing backend + Skia software
//! renderer. Set `AIRA_CHIP_SNAPSHOT_DIR` to export PPM frames as evidence.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use aira_ui::{AppWindow, RemixEffectItem};
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel};

const BG: (u8, u8, u8) = (0x0F, 0x0E, 0x27); // Theme.background (Graphite default)
const SURFACE: (u8, u8, u8) = (0x06, 0x05, 0x0F); // Theme.surface
const PRIMARY: (u8, u8, u8) = (0xFD, 0xC5, 0xE2);

fn advance(ms: u64) {
    let steps = (ms / 16).max(1);
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis((ms / steps).max(1)));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

fn snapshot(ui: &AppWindow) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
    ui.window().take_snapshot().expect("render snapshot")
}

fn rgb(shot: &slint::SharedPixelBuffer<slint::Rgba8Pixel>, x: u32, y: u32) -> (u8, u8, u8) {
    let px = &shot.as_slice()[(y * shot.width() + x) as usize];
    (px.r, px.g, px.b)
}

fn close(a: (u8, u8, u8), b: (u8, u8, u8), tol: i32) -> bool {
    (a.0 as i32 - b.0 as i32).abs() <= tol
        && (a.1 as i32 - b.1 as i32).abs() <= tol
        && (a.2 as i32 - b.2 as i32).abs() <= tol
}

fn differs(a: (u8, u8, u8), b: (u8, u8, u8), min: i32) -> bool {
    (a.0 as i32 - b.0 as i32).abs() > min
        || (a.1 as i32 - b.1 as i32).abs() > min
        || (a.2 as i32 - b.2 as i32).abs() > min
}

fn dump(shot: &slint::SharedPixelBuffer<slint::Rgba8Pixel>, name: &str) {
    let Ok(dir) = std::env::var("AIRA_CHIP_SNAPSHOT_DIR") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let w = shot.width() as usize;
    let h = shot.height() as usize;
    let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
    for px in shot.as_slice() {
        ppm.extend_from_slice(&[px.r, px.g, px.b]);
    }
    let _ = std::fs::write(std::path::Path::new(&dir).join(name), ppm);
}

fn pointer(ui: &AppWindow, pos: (f32, f32), pressed: bool) {
    let position = LogicalPosition::new(pos.0, pos.1);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    if pressed {
        ui.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
    } else {
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    }
    advance(16);
}

fn click(ui: &AppWindow, pos: (f32, f32)) {
    pointer(ui, pos, true);
    pointer(ui, pos, false);
    advance(48);
}

fn effect_model(ids: &[&str], active: &[&str]) -> ModelRc<RemixEffectItem> {
    ModelRc::new(VecModel::from(
        ids.iter()
            .map(|id| RemixEffectItem {
                id: (*id).into(),
                label: (*id).into(),
                active: active.contains(id),
            })
            .collect::<Vec<_>>(),
    ))
}

/// Locate a rendered text label (source English or bundled Russian catalog) and return its
/// absolute bounds: (left, top, right, bottom, center_x, center_y).
fn find_label(ui: &AppWindow, labels: &[&str]) -> (f32, f32, f32, f32, f32, f32) {
    let wanted: Vec<String> = labels.iter().map(|s| s.to_string()).collect();
    let handle = ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(move |h| {
            h.accessible_label()
                .map(|l| wanted.iter().any(|w| l.as_str() == w))
                .unwrap_or(false)
        })
        .find_first()
        .unwrap_or_else(|| panic!("label {:?} not found", labels.first()));
    let pos = handle.absolute_position();
    let size = handle.size();
    (
        pos.x,
        pos.y,
        pos.x + size.width,
        pos.y + size.height,
        pos.x + size.width / 2.0,
        pos.y + size.height / 2.0,
    )
}

fn snapshot_view(ui: &AppWindow, name: &str) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
    let shot = snapshot(ui);
    dump(&shot, name);
    shot
}

fn init_platform() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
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

/// Pill geometry for a 32 px chip centred in a 38 px strip row: returns the strip bounds and
/// the pill bounds inferred from the label's text centre. Everything is in whole pixels.
struct PillBox {
    cx: u32,
    cy: u32,
    strip_top: u32,
    strip_bottom: u32, // exclusive
    pill_top: u32,
    pill_bottom: u32, // exclusive
}

fn pill_box(cy: f32, row_height: i32) -> PillBox {
    let cy_i = cy.round() as i32;
    let pill_top = cy_i - 16;
    let pill_bottom = pill_top + 32;
    let strip_top = pill_top - (row_height - 32) / 2;
    let strip_bottom = strip_top + row_height;
    PillBox {
        cx: 0,
        cy: cy_i as u32,
        strip_top: strip_top as u32,
        strip_bottom: strip_bottom as u32,
        pill_top: pill_top as u32,
        pill_bottom: pill_bottom as u32,
    }
}

fn fx_app() -> AppWindow {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    ui.set_active_page("home".into());
    ui.set_now_title("Midnight City".into());
    ui.set_now_subtitle("M83".into());
    ui.set_now_artist("M83".into());
    ui.set_now_track_id("track-chip-clip".into());
    ui.set_remix_speed_effects(effect_model(&["slowed", "sped-up", "nightcore"], &[]));
    ui.set_remix_tone_effects(effect_model(&["reverb", "8d-audio", "vaporwave"], &[]));
    ui.set_eq_enabled(true);
    ui.set_eq_preset("Rock".into());
    ui.set_eq_preamp(0.45);
    ui.set_show_speed_sheet(true);
    ui.show().expect("show window");
    advance(320);
    ui
}

fn assert_clean_below(
    shot: &slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    pill: &PillBox,
    x: u32,
    what: &str,
) {
    // Rows between the pill bottom and the strip's clip boundary must be the plain parent
    // background: no drop-shadow halo and no pill fill touching the clip edge.
    for y in [
        pill.pill_bottom,
        pill.pill_bottom + 1,
        pill.strip_bottom - 1,
    ] {
        assert!(y < pill.strip_bottom);
        let px = rgb(shot, x, y);
        assert!(
            close(px, BG, 2),
            "{what}: strip row y={y} below 32px pill (pill_bottom={}, strip_bottom={}) must be clean background {BG:?}, got {px:?}",
            pill.pill_bottom,
            pill.strip_bottom
        );
    }
}

fn assert_clean_edges(
    shot: &slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    pill: &PillBox,
    x: u32,
    what: &str,
) {
    for y in [pill.strip_top, pill.strip_bottom - 1] {
        let px = rgb(shot, x, y);
        assert!(
            close(px, BG, 3),
            "{what}: pressed/grown pill must keep clearance from the strip clip at y={y} (strip {}..{}), got {px:?}",
            pill.strip_top,
            pill.strip_bottom
        );
    }
}

fn scenario_filter_and_remix_chips() {
    let ui = fx_app();

    // ---------- EQ preset FilterChip strip ----------
    // Second chip is "Bass Boost" ("Усиление басов"); inactive because preset is Rock.
    let (bass_l, _, bass_r, _, _, bass_cy) = find_label(&ui, &["Bass Boost", "Усиление басов"]);
    let mut pill = pill_box(bass_cy, 36);
    pill.cx = ((bass_l + bass_r) / 2.0) as u32;
    let fill_x = pill.cx;
    let fill_y = pill.pill_top + 5; // inside the pill fill, above the glyphs

    let before = snapshot_view(&ui, "fx_eq_before.ppm");
    let chip_fill = rgb(&before, fill_x, fill_y);
    assert!(
        close(chip_fill, SURFACE, 6) || close(chip_fill, (0x2B, 0x2B, 0x33), 12),
        "EQ inactive chip top-fill at ({fill_x},{fill_y}) should be surface/border, got {chip_fill:?}"
    );
    assert_clean_below(&before, &pill, fill_x, "EQ inactive chip");

    // No shadow bleeding into the 6 px gap left of the second chip (first chip is inactive).
    let gap_x = (bass_l - 16.0 - 3.0).round() as u32;
    let gap = rgb(&before, gap_x, pill.cy);
    assert!(
        close(gap, BG, 2),
        "gap between EQ chips at x={gap_x} must be clean card background (no drop shadow), got {gap:?}"
    );

    // Press-and-hold the inactive chip: the grow spring settles and the pill stays inside the
    // strip clip on both sides (the old 34 px row clipped the 35 px pressed pill).
    let press_pos = (pill.cx as f32, pill.cy as f32);
    pointer(&ui, press_pos, true);
    advance(420);
    let pressed = snapshot_view(&ui, "fx_eq_pressed.ppm");
    assert!(
        differs(rgb(&pressed, fill_x, fill_y), BG, 8),
        "pressed EQ chip should still be visibly filled"
    );
    assert_clean_edges(&pressed, &pill, fill_x, "EQ FilterChip");
    pointer(&ui, press_pos, false);
    advance(360);
    let released = snapshot_view(&ui, "fx_eq_released.ppm");
    assert_clean_below(&released, &pill, fill_x, "EQ released chip");

    // Selected EQ chip (first "Flat"/"Ровный" after click, primary pink) keeps its pill border
    // clear of the strip clip and still emits eq-preset. The headless test has no host loop, so
    // record the callback then apply the host-style property sync manually.
    let (flat_l, flat_t, flat_r, flat_b, flat_cx, flat_cy) = find_label(&ui, &["Flat", "Ровный"]);
    let _ = (flat_l, flat_t, flat_r, flat_b);
    let preset_events = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let events = preset_events.clone();
        ui.on_setting_changed(move |section, value| {
            if section.as_str() == "eq-preset" {
                events.borrow_mut().push(value.to_string());
            }
        });
    }
    click(&ui, (flat_cx, flat_cy));
    assert!(
        preset_events.borrow().iter().any(|v| v == "Flat"),
        "EQ preset chip click must still emit setting-changed(eq-preset, Flat), got {:?}",
        preset_events.borrow()
    );
    ui.set_eq_preset("Flat".into());
    advance(220);
    let selected = snapshot_view(&ui, "fx_eq_selected.ppm");
    let sel_pill = pill_box(flat_cy, 36);
    let sel_fill_y = sel_pill.pill_top + 5;
    let pink = rgb(&selected, flat_cx as u32, sel_fill_y);
    assert!(
        close(pink, PRIMARY, 6),
        "selected EQ chip fill should be primary pink, got {pink:?}"
    );
    assert_clean_edges(&selected, &sel_pill, flat_cx as u32, "selected FilterChip");

    // ---------- RemixChip strip (first chip "slowed") ----------
    let (slow_l, _, slow_r, _, _, slow_cy) = find_label(&ui, &["slowed"]);
    let mut remix = pill_box(slow_cy, 36);
    remix.cx = ((slow_l + slow_r) / 2.0) as u32;
    // RemixChip has 14 px horizontal padding when unselected; sample within the left padding.
    let remix_fill_x = (slow_l - 7.0).round() as u32;
    let remix_fill_y = remix.pill_top + 5;

    let remix_before = snapshot_view(&ui, "fx_remix_before.ppm");
    let remix_fill = rgb(&remix_before, remix_fill_x, remix_fill_y);
    assert!(
        close(remix_fill, SURFACE, 6),
        "inactive remix chip should be Theme.surface, got {remix_fill:?}"
    );
    assert_clean_below(&remix_before, &remix, remix.cx, "inactive RemixChip");

    let remix_press = (remix.cx as f32, remix.cy as f32);
    pointer(&ui, remix_press, true);
    advance(420);
    let remix_pressed = snapshot_view(&ui, "fx_remix_pressed.ppm");
    assert!(
        differs(rgb(&remix_pressed, remix_fill_x, remix_fill_y), BG, 8),
        "pressed remix chip should stay visibly filled"
    );
    assert_clean_edges(&remix_pressed, &remix, remix.cx, "RemixChip");
    pointer(&ui, remix_press, false);
    advance(360);
    let remix_released = snapshot_view(&ui, "fx_remix_released.ppm");
    assert_clean_below(&remix_released, &remix, remix.cx, "released RemixChip");
}

fn scenario_library_filter_chips() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    ui.set_active_page("library".into());
    ui.set_library_tab("your".into());
    ui.show().expect("show window");
    advance(360);

    // First library chip is selected (primary pink); its 44 px strip row leaves generous margin.
    let (lib_l, _, lib_r, _, lib_cx, lib_cy) =
        find_label(&ui, &["Your library", "Ваша библиотека"]);
    let pill = pill_box(lib_cy, 44);
    let fill_x = lib_cx as u32;
    let fill_y = pill.pill_top + 5;
    let _ = (lib_l, lib_r);

    let shot = snapshot_view(&ui, "library_chips.ppm");
    let selected = rgb(&shot, fill_x, fill_y);
    assert!(
        close(selected, PRIMARY, 8),
        "library selected chip top-fill should be primary pink, got {selected:?}"
    );
    assert_clean_below(&shot, &pill, fill_x, "library selected chip");

    let pos = (lib_cx, lib_cy);
    pointer(&ui, pos, true);
    advance(420);
    let pressed = snapshot_view(&ui, "library_chips_pressed.ppm");
    assert!(
        differs(rgb(&pressed, fill_x, fill_y), BG, 8),
        "pressed library chip stays filled"
    );
    assert_clean_edges(&pressed, &pill, fill_x, "library FilterChip");
    pointer(&ui, pos, false);
    advance(360);
}

#[test]
fn chip_strips_do_not_clip_shadows_or_pressed_pills() {
    init_platform();
    scenario_filter_and_remix_chips();
    scenario_library_filter_chips();
}
