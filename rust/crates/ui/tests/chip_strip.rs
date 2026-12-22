//! Headless interaction checks for horizontal chip strips, carousels and the in-place
//! Home feed. Uses Slint's testing backend with the Skia software rasterizer.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem, GenreChip, HomeRowItem, RemixEffectItem};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc, SharedPixelBuffer, VecModel,
};

static BACKEND: Once = Once::new();

fn init_backend() {
    BACKEND.call_once(|| {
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

fn pointer(ui: &AppWindow, kind: &str, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    match kind {
        "move" => ui
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position }),
        "down" => ui.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        }),
        "up" => ui.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        }),
        _ => unreachable!(),
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    pointer(ui, "move", x, y);
    pointer(ui, "down", x, y);
    pointer(ui, "up", x, y);
    advance(32);
}

fn wheel(ui: &AppWindow, x: f32, y: f32, dx: f32, dy: f32) {
    let position = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position,
        delta_x: dx,
        delta_y: dy,
    });
    advance(32);
}

/// Click across a horizontal chip row and collect every emitted chip id.
fn scan_chip_hits(
    ui: &AppWindow,
    log: &Rc<RefCell<Vec<String>>>,
    y: f32,
    x_from: i32,
    x_to: i32,
    step: i32,
) -> Vec<String> {
    let mut hits = Vec::new();
    let mut x = x_from;
    while x <= x_to {
        log.borrow_mut().clear();
        click(ui, x as f32, y);
        advance(20);
        if let Some(id) = log.borrow().last().cloned() {
            hits.push(id);
        }
        x += step;
    }
    hits
}

fn drag(ui: &AppWindow, x0: f32, y: f32, x1: f32) {
    pointer(ui, "move", x0, y);
    pointer(ui, "down", x0, y);
    let steps = 8;
    for step in 1..=steps {
        let x = x0 + (x1 - x0) * step as f32 / steps as f32;
        pointer(ui, "move", x, y);
    }
    pointer(ui, "up", x1, y);
    advance(80);
}

fn long_chips() -> Vec<GenreChip> {
    (0..36)
        .map(|i| GenreChip {
            id: format!("genre-{i}").into(),
            name: format!("Long filter chip label {i}").into(),
        })
        .collect()
}

fn scenario_home_chip_row_scrolls_with_arrows_wheel_drag_and_keeps_chips_clickable() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.set_home_chips(ModelRc::new(VecModel::from(long_chips())));
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    advance(300);

    let selected = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let selected = selected.clone();
        ui.on_home_genre_selected(move |id| selected.borrow_mut().push(id.to_string()));
    }

    // First chip starts after the 80 px rail + 15 px strip inset and is clickable.
    click(&ui, 130.0, 86.0);
    assert_eq!(
        selected.borrow().last().map(String::as_str),
        Some("genre-0"),
        "first home chip should be clickable before scrolling"
    );

    // Right arrow animates the strip forward; the old first chip is no longer under x=130.
    let before = snapshot(&ui);
    click(&ui, 1220.0, 87.0);
    advance(120);
    let mid = snapshot(&ui);
    assert_ne!(
        before.as_slice(),
        mid.as_slice(),
        "right arrow should animate the overflowing chip row"
    );
    advance(180);
    // Chip 0 originally covers the x=108..165 region; after scrolling forward it must be gone
    // from that region (proves actual scroll, not merely that some later chip exists).
    let hits = scan_chip_hits(&ui, &selected, 86.0, 108, 165, 7);
    assert!(
        !hits.iter().any(|id| id == "genre-0") && !hits.is_empty(),
        "after right arrow the first chip must scroll out of the left region, got {hits:?}"
    );

    // Left arrow animates back and restores the first chip at its original position.
    click(&ui, 95.0, 87.0);
    advance(300);
    selected.borrow_mut().clear();
    click(&ui, 130.0, 86.0);
    assert_eq!(
        selected.borrow().last().map(String::as_str),
        Some("genre-0"),
        "left arrow should scroll the chip row back to the start"
    );

    // A normal vertical mouse-wheel notch over the row pans it horizontally.
    let before = snapshot(&ui);
    wheel(&ui, 360.0, 86.0, 0.0, -240.0);
    let after_wheel = snapshot(&ui);
    assert_ne!(
        before.as_slice(),
        after_wheel.as_slice(),
        "vertical wheel over home chips should pan the row horizontally"
    );
    let hits = scan_chip_hits(&ui, &selected, 86.0, 108, 165, 7);
    assert!(
        !hits.iter().any(|id| id == "genre-0") && !hits.is_empty(),
        "wheel must actually shift the first chip out of the left region: {hits:?}"
    );

    // Horizontal trackpad delta works too.
    let before_h = snapshot(&ui);
    wheel(&ui, 360.0, 86.0, -240.0, 0.0);
    let after_h = snapshot(&ui);
    assert_ne!(
        before_h.as_slice(),
        after_h.as_slice(),
        "horizontal wheel delta should pan the chip row"
    );
    let hits = scan_chip_hits(&ui, &selected, 86.0, 108, 165, 7);
    assert!(
        !hits.iter().any(|id| id == "genre-0") && !hits.is_empty(),
        "horizontal wheel delta must also keep the first chip scrolled away: {hits:?}"
    );

    // Drag-pan: press on a chip and drag left, moving the row horizontally.
    click(&ui, 95.0, 87.0);
    advance(300);
    selected.borrow_mut().clear();
    click(&ui, 130.0, 86.0);
    assert_eq!(
        selected.borrow().last().map(String::as_str),
        Some("genre-0"),
        "left arrow should return to the start before drag-pan"
    );
    let before_drag = snapshot(&ui);
    drag(&ui, 250.0, 86.0, 30.0);
    let after_drag = snapshot(&ui);
    assert_ne!(
        before_drag.as_slice(),
        after_drag.as_slice(),
        "pointer drag on the chip row should pan it horizontally"
    );
    let hits = scan_chip_hits(&ui, &selected, 86.0, 108, 165, 7);
    assert!(
        !hits.iter().any(|id| id == "genre-0") && !hits.is_empty(),
        "drag-pan must shift the first chip out of the left region: {hits:?}"
    );
}

fn mock_card(i: usize) -> CardItem {
    let mut buffer = SharedPixelBuffer::<slint::Rgba8Pixel>::new(8, 8);
    for (idx, px) in buffer.make_mut_slice().iter_mut().enumerate() {
        *px = slint::Rgba8Pixel {
            r: (40 + i * 30 + idx) as u8,
            g: 120,
            b: 200,
            a: 255,
        };
    }
    CardItem {
        id: format!("track:{i}").into(),
        title: format!("Home card {i}").into(),
        subtitle: format!("Artist {i}").into(),
        artists: format!("Artist {i}").into(),
        cover: Image::from_rgba8(buffer),
        is_round: false,
        liked: false,
        disliked: false,
    }
}

fn home_row(title: &str, key: &str, cards: Vec<CardItem>) -> HomeRowItem {
    HomeRowItem {
        title: title.into(),
        list_key: key.into(),
        items: ModelRc::new(VecModel::from(cards)),
    }
}

fn scenario_home_chip_and_explore_shortcut_replace_home_in_place_while_header_stays() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.set_home_chips(ModelRc::new(VecModel::from(long_chips())));
    ui.set_home_shortcuts(ModelRc::new(VecModel::from(vec![
        GenreChip {
            id: "0".into(),
            name: "New releases".into(),
        },
        GenreChip {
            id: "1".into(),
            name: "Charts".into(),
        },
    ])));
    ui.set_home_rows(ModelRc::new(VecModel::from(vec![home_row(
        "Base Home shelf",
        "home-row1",
        (0..8).map(mock_card).collect(),
    )])));
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    advance(300);

    let genre_hits = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let hits = genre_hits.clone();
        ui.on_home_genre_selected(move |id| hits.borrow_mut().push(id.to_string()));
    }
    let shortcut_hits = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let hits = shortcut_hits.clone();
        ui.on_explore_shortcut_selected(move |id| hits.borrow_mut().push(id.to_string()));
    }

    // The embedded Explore shortcut chip row renders in Home and emits shortcut callbacks.
    let base_shot = snapshot(&ui);
    click(&ui, 150.0, 173.0);
    assert_eq!(
        shortcut_hits.borrow().last().map(String::as_str),
        Some("0"),
        "embedded Explore shortcut chip should be clickable on Home, got {:?}",
        shortcut_hits.borrow()
    );
    assert_eq!(
        ui.get_active_page().as_str(),
        "home",
        "selecting an Explore shortcut must not navigate away from Home"
    );

    // Selecting a Home chip updates the selected chip and emits home-genre-selected.
    click(&ui, 130.0, 86.0);
    assert_eq!(
        genre_hits.borrow().last().map(String::as_str),
        Some("genre-0")
    );
    assert_eq!(ui.get_home_chip_id().as_str(), "genre-0");
    assert_eq!(ui.get_active_page().as_str(), "home");
    // Let the selected-chip width/background/motion spring settle before comparing the header.
    advance(1200);
    let base_after_chip = snapshot(&ui);

    // Host starts an in-place genre filter: header top 112 px stays identical while the body
    // shows the loading skeleton.
    ui.set_home_overlay_mode(true);
    ui.set_home_overlay_loading(true);
    ui.set_home_genre_mode(true);
    ui.set_home_rows(ModelRc::new(VecModel::from(Vec::<HomeRowItem>::new())));
    advance(120);
    let loading_shot = snapshot(&ui);
    let w = base_shot.width() as usize;
    let mut changed_header = Vec::new();
    for i in 0..112 * w {
        let a = &base_after_chip.as_slice()[i];
        let b = &loading_shot.as_slice()[i];
        if a.r != b.r || a.g != b.g || a.b != b.b || a.a != b.a {
            changed_header.push((i % w, i / w, *a, *b));
            if changed_header.len() >= 8 { break; }
        }
    }
    assert!(
        changed_header.is_empty() && loading_shot.width() == base_shot.width(),
        "Home header/title/chips must stay mounted while genre feed loads in place; changed={changed_header:?}"
    );
    assert_ne!(
        base_after_chip.as_slice(),
        loading_shot.as_slice(),
        "loading state should replace the Home feed body"
    );

    // Host publishes the genre shelves: still Home, same header, new sections in place.
    ui.set_home_overlay_loading(false);
    ui.set_home_overlay_title("В дороге".into());
    ui.set_home_rows(ModelRc::new(VecModel::from(vec![
        home_row(
            "В дороге: плейлисты",
            "home-overlay-row1",
            (0..8).map(mock_card).collect(),
        ),
        home_row(
            "В дороге: альбомы",
            "home-overlay-row2",
            (3..9).map(mock_card).collect(),
        ),
    ])));
    advance(120);
    let genre_shot = snapshot(&ui);
    assert_eq!(ui.get_active_page().as_str(), "home");
    assert!(ui.get_home_overlay_mode());
    assert!(ui.get_home_genre_mode());
    assert_ne!(
        loading_shot.as_slice(),
        genre_shot.as_slice(),
        "genre shelves should replace the loading skeleton inside Home"
    );
    let header_unchanged = (0..112 * w).all(|i| {
        let a = &base_after_chip.as_slice()[i];
        let b = &genre_shot.as_slice()[i];
        a.r == b.r && a.g == b.g && a.b == b.b && a.a == b.a
    });
    assert!(
        header_unchanged,
        "Home header must remain unchanged after genre feed replaces the body"
    );
}

fn remix_model(ids: &[&str], active: &[&str]) -> ModelRc<RemixEffectItem> {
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

fn scenario_remix_and_eq_chip_rows_scroll_with_arrows_wheel_and_drag() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    ui.set_active_page("home".into());
    ui.set_now_visible(true);
    ui.set_show_speed_sheet(true);
    ui.set_remix_speed_effects(remix_model(
        &[
            "slowed",
            "super-slowed",
            "ultra-slowed",
            "sped-up",
            "ultra-sped-up",
            "nightcore",
            "nightcore-plus",
            "daycore",
            "daycore-plus",
        ],
        &[],
    ));
    ui.set_remix_tone_effects(remix_model(
        &[
            "reverb",
            "8d-audio",
            "16d-audio",
            "chopped-and-screwed",
            "muffled",
            "vaporwave",
            "bass-boosted",
            "earrape",
            "lofi",
            "underwater",
            "radio",
        ],
        &[],
    ));
    ui.set_eq_preset("Flat".into());
    ui.show().expect("show window");
    advance(300);

    let toggled = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let toggled = toggled.clone();
        ui.on_toggle_remix_effect(move |id| toggled.borrow_mut().push(id.to_string()));
    }
    let eq_changes = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let eq_changes = eq_changes.clone();
        ui.on_setting_changed(move |section, value| {
            if section == "eq-preset" {
                eq_changes.borrow_mut().push(value.to_string());
            }
        });
    }

    // Speed & pitch remix row (9 long chips overflow the 560 px popover row).
    // Its right arrow sits at the row's right edge; after animating, the first chip is gone.
    let speed_y = 238.0;
    click(&ui, 690.0, speed_y);
    assert_eq!(toggled.borrow().last().map(String::as_str), Some("slowed"));

    let before = snapshot(&ui);
    click(&ui, 1222.0, speed_y);
    advance(80);
    let mid = snapshot(&ui);
    assert_ne!(
        before.as_slice(),
        mid.as_slice(),
        "remix speed row right arrow should animate scrolling"
    );
    advance(220);
    let hits = scan_chip_hits(&ui, &toggled, speed_y, 702, 950, 12);
    assert!(
        !hits.iter().any(|id| id == "slowed") && hits.iter().any(|id| id != "slowed"),
        "remix speed row must actually scroll (first chip no longer at the left edge): {hits:?}"
    );

    // Left arrow animates back; first chip is clickable again.
    click(&ui, 686.0, speed_y);
    advance(300);
    toggled.borrow_mut().clear();
    click(&ui, 690.0, speed_y);
    assert_eq!(
        toggled.borrow().last().map(String::as_str),
        Some("slowed"),
        "remix speed left arrow should bring the first chip back"
    );

    // Vertical wheel over the remix row pans it horizontally.
    let before = snapshot(&ui);
    wheel(&ui, 900.0, speed_y, 0.0, -300.0);
    let after_wheel = snapshot(&ui);
    assert_ne!(
        before.as_slice(),
        after_wheel.as_slice(),
        "wheel over remix chips should pan the row horizontally"
    );
    let hits = scan_chip_hits(&ui, &toggled, speed_y, 760, 950, 12);
    assert!(
        !hits.iter().any(|id| id == "slowed") && hits.iter().any(|id| id != "slowed"),
        "wheel must shift remix chips past the left edge: {hits:?}"
    );

    // Drag-pan over the remix row.
    click(&ui, 686.0, speed_y);
    advance(300);
    toggled.borrow_mut().clear();
    click(&ui, 690.0, speed_y);
    assert_eq!(
        toggled.borrow().last().map(String::as_str),
        Some("slowed"),
        "left arrow should reset the remix row before drag-pan"
    );
    let before_drag = snapshot(&ui);
    drag(&ui, 690.0, speed_y, 440.0);
    let after_drag = snapshot(&ui);
    assert_ne!(
        before_drag.as_slice(),
        after_drag.as_slice(),
        "drag-pan should scroll the remix chip row"
    );
    // Start the probe right of the left arrow (676..696) so we don't click the arrow itself.
    let hits = scan_chip_hits(&ui, &toggled, speed_y, 700, 820, 8);
    assert!(
        !hits.iter().any(|id| id == "slowed") && hits.iter().any(|id| id != "slowed"),
        "drag-pan must shift remix chips past the left edge: {hits:?}"
    );

    // Space & tone remix row also scrolls with its arrow.
    toggled.borrow_mut().clear();
    click(&ui, 690.0, 294.0);
    assert_eq!(
        toggled.borrow().last().map(String::as_str),
        Some("reverb"),
        "first space & tone chip should be clickable before scrolling"
    );
    let tone_before = snapshot(&ui);
    click(&ui, 1222.0, 294.0);
    advance(300);
    let tone_after = snapshot(&ui);
    assert_ne!(
        tone_before.as_slice(),
        tone_after.as_slice(),
        "space & tone remix chip row should scroll with its arrow"
    );
    let hits = scan_chip_hits(&ui, &toggled, 294.0, 702, 950, 12);
    assert!(
        !hits.iter().any(|id| id == "reverb") && hits.iter().any(|id| id != "reverb"),
        "space & tone row must actually scroll with its arrow: {hits:?}"
    );

    // EQ preset row in the popover uses the same scrollable/animated ChipStrip.
    let eq_y = 399.0;
    let eq_before = snapshot(&ui);
    click(&ui, 1222.0, eq_y);
    advance(300);
    let eq_after = snapshot(&ui);
    assert_ne!(
        eq_before.as_slice(),
        eq_after.as_slice(),
        "EQ preset chip row should scroll with its arrow"
    );
    // The first Flat chip scrolled off; scanning its old region must find other presets, not Flat.
    let hits = scan_chip_hits(&ui, &eq_changes, eq_y, 702, 900, 12);
    assert!(
        !hits.iter().any(|id| id == "Flat") && hits.iter().any(|id| id != "Flat"),
        "EQ row must actually scroll instead of re-clicking Flat: {hits:?}"
    );
    // Left arrow returns and Flat is clickable again.
    click(&ui, 688.0, eq_y);
    advance(300);
    eq_changes.borrow_mut().clear();
    click(&ui, 700.0, eq_y);
    assert_eq!(
        eq_changes.borrow().last().map(String::as_str),
        Some("Flat"),
        "EQ left arrow should scroll Flat back under the pointer"
    );
}

#[test]
fn chip_strips_home_overlay_and_remix_eq_rows_work() {
    // Slint's testing platform is thread-affine; run all scenarios on this one test thread.
    init_backend();
    scenario_home_chip_row_scrolls_with_arrows_wheel_drag_and_keeps_chips_clickable();
    scenario_home_chip_and_explore_shortcut_replace_home_in_place_while_header_stays();
    scenario_remix_and_eq_chip_rows_scroll_with_arrows_wheel_and_drag();
}
