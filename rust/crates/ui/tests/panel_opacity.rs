//! Headless checks for the granular translucent panel backgrounds:
//! * Theme Studio exposes labeled, accessible 0%..100% sliders for the left navigation rail, the
//!   bottom MiniPlayerBar and the compact/maximized Now Playing side pane, wired to
//!   `panel-opacity-changed` (host persists in AppSettings.appearance);
//! * pixel proof that only those panel backgrounds fade (semantic Theme colours with alpha)
//!   over the theme background and over a custom photo background, while icons/text and the
//!   rest of the window stay opaque;
//! * RU/EN labels present in the Slint source and bundled Russian catalog.
//!
//! Run with: `cargo test -p aira-ui --offline --test panel_opacity`

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem};
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    VecModel,
};

const BG: (u8, u8, u8) = (0xC8, 0x3C, 0x28); // custom theme background (red-orange)
const SURFACE: (u8, u8, u8) = (0x14, 0x28, 0x78); // custom theme surface (blue)
const PHOTO: (u8, u8, u8) = (0x00, 0xC8, 0x00); // custom photo background (green)

static PLATFORM: Once = Once::new();

fn init_platform() {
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

fn settle() {
    for _ in 0..24 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

fn solid_image(rgb: (u8, u8, u8)) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel {
            r: rgb.0,
            g: rgb.1,
            b: rgb.2,
            a: 255,
        };
    }
    Image::from_rgba8(buffer)
}

struct Shot {
    w: u32,
    px: Vec<Rgba8Pixel>,
}

impl Shot {
    fn at(&self, x: u32, y: u32) -> (u8, u8, u8) {
        let p = self.px[(y * self.w + x) as usize];
        (p.r, p.g, p.b)
    }
}

fn shot(ui: &AppWindow) -> Shot {
    let snap = ui.window().take_snapshot().expect("render snapshot");
    Shot {
        w: snap.width(),
        px: snap.as_slice().to_vec(),
    }
}

fn close_rgb(actual: (u8, u8, u8), expected: (u8, u8, u8), tol: i32) -> bool {
    (actual.0 as i32 - expected.0 as i32).abs() <= tol
        && (actual.1 as i32 - expected.1 as i32).abs() <= tol
        && (actual.2 as i32 - expected.2 as i32).abs() <= tol
}

fn blend_over(top: (u8, u8, u8), bottom: (u8, u8, u8), alpha: f32) -> (u8, u8, u8) {
    let mix = |t: u8, b: u8| {
        (t as f32 * alpha + b as f32 * (1.0 - alpha))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (
        mix(top.0, bottom.0),
        mix(top.1, bottom.1),
        mix(top.2, bottom.2),
    )
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
}

fn slider_center(ui: &AppWindow, labels: &[&str]) -> Option<(f32, f32, f32)> {
    ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::Slider)
        .find_all()
        .into_iter()
        .find(|h| {
            h.accessible_label()
                .map(|l| labels.iter().any(|wanted| *wanted == l.as_str()))
                .unwrap_or(false)
        })
        .map(|h| {
            let pos = h.absolute_position();
            let size = h.size();
            (
                pos.x as f32,
                pos.y as f32 + size.height as f32 / 2.0,
                size.width as f32,
            )
        })
}

fn count_color(
    shot: &Shot,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    rgb: (u8, u8, u8),
    tol: i32,
) -> u32 {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            if close_rgb(shot.at(x, y), rgb, tol) {
                n += 1;
            }
        }
    }
    n
}

fn scenario_settings_sliders_are_labeled_accessible_and_live() {
    let _ = slint::select_bundled_translation("ru");
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("settings".into());
    // Dedicated Theme Studio page opened from Settings > Theme, Opacity group in the editor.
    ui.set_settings_page("theme".into());
    ui.set_studio_tab("themes".into());
    ui.set_studio_group("opacity".into());
    ui.show().expect("show studio");
    ui.window().set_size(LogicalSize::new(1280.0, 1600.0));
    settle();

    let changes = Rc::new(RefCell::new(Vec::<(String, f32)>::new()));
    {
        let changes = changes.clone();
        let weak = ui.as_weak();
        ui.on_panel_opacity_changed(move |panel, value| {
            if let Some(ui) = weak.upgrade() {
                // Same mapping the desktop host uses (0..1 normalized maps directly to 0%..100%).
                let opacity = value.clamp(0.0, 1.0);
                match panel.as_str() {
                    "navigation-rail" => ui.set_navigation_rail_opacity(opacity),
                    "mini-player-bar" => ui.set_mini_player_bar_opacity(opacity),
                    "now-playing-pane" => ui.set_now_playing_pane_opacity(opacity),
                    "chips" => ui.set_chips_opacity(opacity),
                    "cards" => ui.set_cards_opacity(opacity),
                    "dialogs" => ui.set_dialogs_opacity(opacity),
                    "panels" => ui.set_panels_opacity(opacity),
                    _ => return,
                }
            }
            changes.borrow_mut().push((panel.to_string(), value));
        });
    }

    let labels: [&[&str]; 7] = [
        &["Left panel opacity", "Прозрачность левой панели"],
        &[
            "Bottom player bar opacity",
            "Прозрачность нижней панели плеера",
        ],
        &[
            "Player panel and navigation opacity",
            "Прозрачность панели плеера и навигации",
        ],
        &["Chips opacity", "Прозрачность чипов"],
        &["Cards opacity", "Прозрачность карточек"],
        &["Dialogs opacity", "Прозрачность диалогов"],
        &["Panels opacity", "Прозрачность панелей"],
    ];
    for label in labels {
        let (x, y, w) = slider_center(&ui, label).unwrap_or_else(|| {
            panic!("settings slider {label:?} must expose accessible role slider + label")
        });
        assert!(w > 120.0, "slider {label:?} spans the row: width={w}");
        // Click at the 0% end -> normalized 0 -> 0% panel opacity (fully transparent background).
        click(&ui, x + 1.0, y);
        // Click at the midpoint -> normalized ~0.5 -> ~50% panel opacity.
        click(&ui, x + w * 0.5, y);
        // Click at the 100% end -> normalized 1 -> 100% panel opacity.
        click(&ui, x + w - 1.0, y);
    }
    let recorded = changes.borrow();
    assert!(
        recorded
            .iter()
            .any(|(p, v)| p == "navigation-rail" && *v < 0.05),
        "left rail slider emits low-end normalized value: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|(p, v)| p == "mini-player-bar" && (0.4..0.6).contains(v)),
        "bottom bar slider emits midpoint normalized value: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|(p, v)| p == "now-playing-pane" && *v > 0.95),
        "right pane slider emits high-end normalized value: {recorded:?}"
    );
    for panel in ["chips", "cards", "dialogs", "panels"] {
        assert!(
            recorded.iter().any(|(p, v)| p == panel && *v > 0.95),
            "{panel} opacity slider emits high-end normalized value: {recorded:?}"
        );
    }
    drop(recorded);
    // Slider values drive the root properties immediately (live preview).
    assert!(
        (ui.get_navigation_rail_opacity() - 1.0).abs() < 0.02,
        "left rail reaches ~100% at the right end, got {}",
        ui.get_navigation_rail_opacity()
    );
    assert!(
        (ui.get_mini_player_bar_opacity() - 1.0).abs() < 0.02,
        "mini bar reaches ~100% at the right end, got {}",
        ui.get_mini_player_bar_opacity()
    );
    assert!(
        (ui.get_now_playing_pane_opacity() - 1.0).abs() < 0.02,
        "right pane reaches ~100% at the right end, got {}",
        ui.get_now_playing_pane_opacity()
    );
    // Sliding to the left end gives 0% (fully transparent foreground panel background); the
    // midpoint gives 50%.
    let (x, y, w) = slider_center(&ui, labels[0]).expect("left slider");
    click(&ui, x + w * 0.5, y);
    assert!(
        (ui.get_navigation_rail_opacity() - 0.5).abs() < 0.03,
        "left rail opacity follows slider midpoint, got {}",
        ui.get_navigation_rail_opacity()
    );
    click(&ui, x + 1.0, y);
    assert!(
        ui.get_navigation_rail_opacity() < 0.02,
        "left rail reaches 0% at the left end, got {}",
        ui.get_navigation_rail_opacity()
    );
    // The bundled Russian catalog localizes the labels (PO LF entries).
    let ru_active = slint::select_bundled_translation("ru").is_ok()
        || slider_center(&ui, &["Прозрачность левой панели"]).is_some();
    assert!(
        ru_active,
        "Russian catalog with panel opacity labels must be bundled"
    );
    settle();
    assert!(
        slider_center(&ui, &["Прозрачность левой панели"]).is_some(),
        "RU left panel opacity label is bundled"
    );
    assert!(
        slider_center(&ui, &["Прозрачность нижней панели плеера"]).is_some(),
        "RU bottom player bar opacity label is bundled"
    );
    assert!(
        slider_center(&ui, &["Прозрачность панели плеера и навигации"]).is_some(),
        "RU right panel opacity label is bundled"
    );
    for ru in [
        "Прозрачность чипов",
        "Прозрачность карточек",
        "Прозрачность диалогов",
        "Прозрачность панелей",
    ] {
        assert!(
            slider_center(&ui, &[ru]).is_some(),
            "RU opacity label {ru:?} is bundled"
        );
    }

    // EN source labels and callback wiring are present for both locales.
    let src = include_str!("../ui/app.slint");
    for needle in [
        "callback panel-opacity-changed(string, float);",
        "panel-changed(panel, v) => { root.apply-panel-opacity(panel, v); }",
        "root.panel-opacity-changed(panel, v);",
        "panel: \"navigation-rail\";",
        "panel: \"mini-player-bar\";",
        "panel: \"now-playing-pane\";",
        "panel: \"chips\";",
        "panel: \"cards\";",
        "panel: \"dialogs\";",
        "panel: \"panels\";",
        "@tr(\"Left panel opacity\")",
        "@tr(\"Bottom player bar opacity\")",
        "@tr(\"Player panel and navigation opacity\")",
        "@tr(\"Chips opacity\")",
        "@tr(\"Cards opacity\")",
        "@tr(\"Dialogs opacity\")",
        "@tr(\"Panels opacity\")",
        "component PaneCollapsePill inherits Rectangle",
        "glyph: root.side-collapsed ? \"chevron-left\" : \"chevron-right\";",
        "accessible-name: root.side-collapsed ? @tr(\"Expand side panel\") : @tr(\"Collapse side panel\");",
    ] {
        assert!(src.contains(needle), "app.slint missing {needle:?}");
    }
}

fn scenario_panel_backgrounds_blend_while_content_stays_opaque() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.set_now_title("Translucent panels".into());
    ui.set_now_subtitle("Aira".into());
    ui.set_now_artist("Aira".into());
    ui.set_now_track_id("opacity-track".into());
    ui.set_now_cover(solid_image((0, 210, 255)));
    ui.set_np_tab("queue".into());
    // Empty queue keeps the probe area plain pane background (no row cards over it).
    ui.set_queue_items(ModelRc::new(VecModel::<CardItem>::from(
        Vec::<CardItem>::new(),
    )));

    // Distinct theme colours make background-only alpha blending unambiguous.
    ui.set_theme_background(slint::Color::from_rgb_u8(BG.0, BG.1, BG.2));
    ui.set_theme_surface(slint::Color::from_rgb_u8(SURFACE.0, SURFACE.1, SURFACE.2));
    // Host apply_theme_to_ui mirrors Theme.surface into the mini-player bar background.
    ui.set_mini_player_background(slint::Color::from_rgb_u8(SURFACE.0, SURFACE.1, SURFACE.2));

    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    settle();

    // ---- 1. Left navigation rail ----
    let base = shot(&ui);
    assert!(
        close_rgb(base.at(10, 250), SURFACE, 2),
        "default 100% rail background is Theme.surface, got {:?}",
        base.at(10, 250)
    );
    let content_before = base.at(640, 400);
    let logo_before = count_color(&base, 16, 16, 64, 64, (0xFD, 0xC5, 0xE2), 26);
    // Locate the opaque accent play circle centre in the mini bar transport row.
    let bar_y = 800 - 84;
    let mut play_cx = 0u32;
    let mut play_cy = 0u32;
    let mut play_n = 0u32;
    for y in (bar_y + 8)..(bar_y + 66) {
        for x in 620..660 {
            if close_rgb(base.at(x, y), (0xFD, 0xC5, 0xE2), 10) {
                play_cx += x;
                play_cy += y;
                play_n += 1;
            }
        }
    }
    assert!(
        play_n > 200,
        "mini bar play accent circle found: {play_n} px"
    );
    let play_px = (play_cx / play_n, play_cy / play_n);
    let play_colour_before = base.at(play_px.0, play_px.1);

    // ---- 2. Bottom MiniPlayerBar ----
    assert!(
        close_rgb(base.at(8, bar_y + 42), SURFACE, 2),
        "default 100% MiniPlayerBar background is Theme.surface, got {:?}",
        base.at(8, bar_y + 42)
    );

    // Fade both backgrounds to 50%: expected blend is Theme.surface.with-alpha(0.5) over the
    // theme background. Text/icons and the page content stay untouched.
    ui.set_navigation_rail_opacity(0.5);
    ui.set_mini_player_bar_opacity(0.5);
    settle();
    let blended = shot(&ui);
    let expected = blend_over(SURFACE, BG, 0.5);
    assert!(
        close_rgb(blended.at(10, 250), expected, 4),
        "rail background blends 50% surface over theme background: got {:?}, expected {:?}",
        blended.at(10, 250),
        expected
    );
    assert!(
        close_rgb(blended.at(8, bar_y + 42), expected, 4),
        "MiniPlayerBar background blends 50% surface over theme background: got {:?}, expected {:?}",
        blended.at(8, bar_y + 42),
        expected
    );
    let content_after = blended.at(640, 400);
    assert!(
        close_rgb(content_after, content_before, 2),
        "only the panels fade; page content background must not change: {content_before:?} -> {content_after:?}"
    );
    let logo_after = count_color(&blended, 16, 16, 64, 64, (0xFD, 0xC5, 0xE2), 26);
    assert!(
        logo_before > 80 && logo_after >= logo_before - 5,
        "rail logo/icon pixels remain opaque: {logo_before} -> {logo_after}"
    );
    let play_colour_after = blended.at(play_px.0, play_px.1);
    assert!(
        close_rgb(play_colour_after, play_colour_before, 1),
        "MiniPlayerBar play control stays fully opaque: {play_colour_before:?} -> {play_colour_after:?}"
    );
    // Root window must never become translucent: no frame pixel has alpha < 255.
    let snap = ui.window().take_snapshot().expect("snapshot");
    assert!(
        snap.as_slice().iter().all(|p| p.a == 255),
        "panel opacity must not make the whole window transparent"
    );

    // 0% hides the foreground panel background completely while content/controls stay opaque.
    ui.set_navigation_rail_opacity(0.0);
    ui.set_mini_player_bar_opacity(0.0);
    settle();
    let zero = shot(&ui);
    assert!(
        close_rgb(zero.at(10, 250), BG, 4),
        "rail at 0% shows the theme background through: {:?} vs {:?}",
        zero.at(10, 250),
        BG
    );
    assert!(
        close_rgb(zero.at(8, bar_y + 42), BG, 4),
        "MiniPlayerBar at 0% shows the theme background through: {:?} vs {:?}",
        zero.at(8, bar_y + 42),
        BG
    );
    let logo_zero = count_color(&zero, 16, 16, 64, 64, (0xFD, 0xC5, 0xE2), 26);
    assert!(
        logo_zero > 80 && logo_zero >= logo_before - 5,
        "rail icons/text stay opaque at 0%: {logo_before} -> {logo_zero}"
    );
    assert!(
        close_rgb(zero.at(play_px.0, play_px.1), play_colour_before, 1),
        "MiniPlayerBar play control stays opaque at 0%: {:?} -> {:?}",
        play_colour_before,
        zero.at(play_px.0, play_px.1)
    );
    let zero_snap = ui.window().take_snapshot().expect("snapshot");
    assert!(
        zero_snap.as_slice().iter().all(|p| p.a == 255),
        "0% panel opacity must not make the window translucent"
    );

    // ---- 3. Maximized Now Playing right side pane ----
    ui.set_now_visible(true);
    ui.set_now_maximized(true);
    settle();
    let probe_x = 1230u32;
    let probe_y = 200u32;
    let max_base = shot(&ui);
    assert!(
        close_rgb(max_base.at(probe_x, probe_y), SURFACE, 2),
        "default 100% right pane background is Theme.surface, got {:?}",
        max_base.at(probe_x, probe_y)
    );
    let tabs_before = count_color(&max_base, 600, 66, 1020, 126, (0xF2, 0xF2, 0xF2), 6);

    ui.set_now_playing_pane_opacity(0.5);
    settle();
    let max_blended = shot(&ui);
    let expected_pane = blend_over(SURFACE, BG, 0.5);
    assert!(
        close_rgb(max_blended.at(probe_x, probe_y), expected_pane, 4),
        "right pane background blends 50% surface over maximized panel background: got {:?}, expected {:?}",
        max_blended.at(probe_x, probe_y),
        expected_pane
    );
    let tabs_after = count_color(&max_blended, 600, 66, 1020, 126, (0xF2, 0xF2, 0xF2), 6);
    assert!(
        tabs_before > 50 && tabs_after + 25 >= tabs_before && tabs_after > 50,
        "right pane tab text stays opaque/readable while only the card background fades: {tabs_before} -> {tabs_after}"
    );
    // ---- 4. Compact SidePane below the artwork follows the same setting ----
    // Probe inside the empty queue pane, rather than the independent MiniPlayerBar.
    ui.set_now_maximized(false);
    settle();
    let compact_x = 1230;
    let compact_y = 650;
    let compact_blended = shot(&ui);
    assert!(
        close_rgb(compact_blended.at(compact_x, compact_y), expected_pane, 4),
        "compact pane inherits 50% opacity from the maximized pane: got {:?}, expected {:?}",
        compact_blended.at(compact_x, compact_y),
        expected_pane
    );
    ui.set_now_playing_pane_opacity(1.0);
    settle();
    let compact_base = shot(&ui);
    assert!(
        close_rgb(compact_base.at(compact_x, compact_y), SURFACE, 2),
        "compact pane at 100% shows Theme.surface: {:?}",
        compact_base.at(compact_x, compact_y)
    );
    ui.set_now_playing_pane_opacity(0.0);
    settle();
    let compact_zero = shot(&ui);
    assert!(
        close_rgb(compact_zero.at(compact_x, compact_y), BG, 4),
        "compact pane at 0% shows the theme background: {:?}",
        compact_zero.at(compact_x, compact_y)
    );
    // At 1280x800 the compact pane's tab text is above the empty queue body (y=424..444).
    let compact_text_before =
        count_color(&compact_base, 900, 420, 1260, 450, (0xF2, 0xF2, 0xF2), 6);
    let compact_text_after = count_color(&compact_zero, 900, 420, 1260, 450, (0xF2, 0xF2, 0xF2), 6);
    assert!(
        compact_text_before > 50 && compact_text_after + 25 >= compact_text_before,
        "compact pane text stays opaque at 0%: {compact_text_before} -> {compact_text_after}"
    );
    assert!(
        close_rgb(
            compact_blended.at(8, bar_y + 42),
            compact_base.at(8, bar_y + 42),
            1
        ) && close_rgb(
            compact_zero.at(8, bar_y + 42),
            compact_base.at(8, bar_y + 42),
            1
        ),
        "side pane opacity leaves the independent MiniPlayerBar unchanged"
    );

    // ---- 5. Custom photo/GIF background stays visible behind the translucent pane ----
    ui.set_now_maximized(true);
    ui.set_background_image(solid_image(PHOTO));
    ui.set_background_image_enabled(true);
    ui.set_background_image_opacity(1.0);
    ui.set_background_opacity(1.0);
    // Read the exact photo+scrim pixel that sits behind the pane by making the pane transparent.
    ui.set_now_playing_pane_opacity(0.0);
    settle();
    let photo_under = shot(&ui);
    let under = photo_under.at(probe_x, probe_y);
    assert!(
        !close_rgb(under, BG, 12) && !close_rgb(under, SURFACE, 12),
        "custom photo background is rendered behind the maximized right pane: {under:?}"
    );
    ui.set_now_playing_pane_opacity(0.5);
    settle();
    let mixed = shot(&ui);
    let expected_custom = blend_over(SURFACE, under, 0.5);
    assert!(
        close_rgb(mixed.at(probe_x, probe_y), expected_custom, 4),
        "translucent right pane blends over the custom photo background: got {:?}, expected {:?}",
        mixed.at(probe_x, probe_y),
        expected_custom
    );
    // The photo itself (in the gap outside the pane) is preserved.
    let photo_gap = mixed.at(555, 200);
    assert!(
        photo_gap.1 > photo_gap.0 && photo_gap.1 > photo_gap.2,
        "custom background remains green-tinted outside the translucent pane: {photo_gap:?}"
    );
    ui.set_now_maximized(false);
    ui.set_now_playing_pane_opacity(0.0);
    settle();
    let compact_photo_under = shot(&ui).at(compact_x, compact_y);
    assert!(
        !close_rgb(compact_photo_under, BG, 12) && !close_rgb(compact_photo_under, SURFACE, 12),
        "custom photo background is rendered behind the compact pane: {compact_photo_under:?}"
    );
    ui.set_now_playing_pane_opacity(0.5);
    settle();
    let compact_photo = shot(&ui).at(compact_x, compact_y);
    let expected_compact_photo = blend_over(SURFACE, compact_photo_under, 0.5);
    assert!(
        close_rgb(compact_photo, expected_compact_photo, 4),
        "compact pane blends over the custom photo: got {compact_photo:?}, expected {expected_compact_photo:?}"
    );
}

#[test]
fn panel_opacity_headless_suite() {
    init_platform();
    scenario_settings_sliders_are_labeled_accessible_and_live();
    // A fresh window keeps the pixel scenario isolated from the tall settings window.
    scenario_panel_backgrounds_blend_while_content_stays_opaque();
}
