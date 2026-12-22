//! Headless theme/picker parity checks (Slint testing backend + Skia software rasterizer):
//! * themed Aira logo (mask tinted with live accent + cut-out face) in the rail on runtime
//!   theme switches (Graphite -> Paper -> Midnight), logged in/out;
//! * track cover placeholders recolour with the theme instead of staying the old brand pink;
//! * digit Chip / RemixChip inactive/selected palettes follow surface/primary tokens;
//! * Sound & remix / equalizer popover panel/card palette follows the live theme;
//! * HSV/HEX color dialog: hue/saturation/brightness sliders, live swatch, typing HEX,
//!   invalid input blocked, Eyedropper callback, Done persistence callback;
//! * Local playlists header order control (moved out of Settings) opens the select dialog.
//!
//! Set `AIRA_THEME_SNAPSHOT_DIR` to export rendered 1280x800/1280x780 frames as PNG evidence.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem, RemixEffectItem};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, Model, ModelRc, Rgba8Pixel, SharedString,
    VecModel,
};

fn backend() {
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

fn advance(ms: u64) {
    let steps = (ms / 16).max(1);
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis((ms / steps).max(1)));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

fn snapshot(ui: &AppWindow) -> slint::SharedPixelBuffer<Rgba8Pixel> {
    ui.window().take_snapshot().expect("render snapshot")
}

fn px(shot: &slint::SharedPixelBuffer<Rgba8Pixel>, x: u32, y: u32) -> (u8, u8, u8, u8) {
    let p = &shot.as_slice()[(y * shot.width() + x) as usize];
    (p.r, p.g, p.b, p.a)
}

fn close_rgb(a: (u8, u8, u8), b: (u8, u8, u8), tol: i32) -> bool {
    (a.0 as i32 - b.0 as i32).abs() <= tol
        && (a.1 as i32 - b.1 as i32).abs() <= tol
        && (a.2 as i32 - b.2 as i32).abs() <= tol
}

fn count_in_rect(
    shot: &slint::SharedPixelBuffer<Rgba8Pixel>,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    pred: impl Fn((u8, u8, u8)) -> bool,
) -> u32 {
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = px(shot, x, y);
            if pred((p.0, p.1, p.2)) {
                n += 1;
            }
        }
    }
    n
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(24);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(32);
}

fn press(ui: &AppWindow, text: impl Into<SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
    advance(5);
}

fn release(ui: &AppWindow, text: impl Into<SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
    advance(5);
}

fn typ(ui: &AppWindow, text: &str) {
    for ch in text.chars() {
        press(ui, ch.to_string());
    }
}

fn select_all(ui: &AppWindow) {
    let ctrl = char::from(slint::platform::Key::Control).to_string();
    press(ui, ctrl.clone());
    press(ui, "a");
    release(ui, "a");
    release(ui, ctrl);
}

fn rgb(r: u8, g: u8, b: u8) -> slint::Color {
    slint::Color::from_rgb_u8(r, g, b)
}

fn argb(a: u8, r: u8, g: u8, b: u8) -> slint::Color {
    slint::Color::from_argb_u8(a, r, g, b)
}

/// Paper preset derived through the same rules as `aira_core::theme::Theme::derive`.
fn apply_paper_theme(ui: &AppWindow) {
    ui.set_theme_background(rgb(0xFA, 0xFA, 0xF7));
    ui.set_theme_surface(rgb(0xF1, 0xF1, 0xEC));
    ui.set_theme_surface_variant(rgb(0xCF, 0xCF, 0xCB));
    ui.set_theme_surface_bright(rgb(0xDC, 0xDC, 0xD8));
    ui.set_theme_surface_dim(rgb(0xFA, 0xFA, 0xF7));
    ui.set_theme_surface_container_lowest(rgb(0xFA, 0xFA, 0xF7));
    ui.set_theme_surface_container_low(rgb(0xEB, 0xEB, 0xE6));
    ui.set_theme_surface_container(rgb(0xE4, 0xE4, 0xE0));
    ui.set_theme_surface_container_high(rgb(0xDE, 0xDE, 0xDA));
    ui.set_theme_surface_container_highest(rgb(0xD6, 0xD6, 0xD1));
    ui.set_theme_primary(rgb(0x2D, 0x6A, 0x4F));
    ui.set_theme_on_primary(rgb(0xFF, 0xFF, 0xFF));
    ui.set_theme_primary_container(rgb(0xD9, 0xE3, 0xDC));
    ui.set_theme_on_primary_container(rgb(0x1B, 0x1B, 0x1F));
    ui.set_theme_secondary(rgb(0x2D, 0x6A, 0x4F));
    ui.set_theme_on_secondary(rgb(0xFF, 0xFF, 0xFF));
    ui.set_theme_secondary_container(rgb(0xE1, 0xE9, 0xE3));
    ui.set_theme_on_secondary_container(rgb(0x1B, 0x1B, 0x1F));
    ui.set_theme_tertiary(rgb(0x2D, 0x6A, 0x4F));
    ui.set_theme_on_tertiary(rgb(0xFF, 0xFF, 0xFF));
    ui.set_theme_tertiary_container(rgb(0xE1, 0xE9, 0xE3));
    ui.set_theme_on_tertiary_container(rgb(0x1B, 0x1B, 0x1F));
    ui.set_theme_text(rgb(0x1F, 0x1F, 0x1F));
    ui.set_theme_on_background(rgb(0x1F, 0x1F, 0x1F));
    ui.set_theme_on_surface(rgb(0x1F, 0x1F, 0x1F));
    ui.set_theme_on_surface_variant(argb(0xB8, 0x1F, 0x1F, 0x1F));
    ui.set_theme_outline(argb(0x8C, 0x1B, 0x1B, 0x1F));
    ui.set_theme_outline_variant(argb(0x4D, 0x1B, 0x1B, 0x1F));
    ui.set_theme_error(rgb(0xBA, 0x1A, 0x1A));
    ui.set_theme_on_error(rgb(0xFF, 0xFF, 0xFF));
    ui.set_theme_error_container(rgb(0xFF, 0xDA, 0xD6));
    ui.set_theme_on_error_container(rgb(0x41, 0x00, 0x02));
    ui.set_theme_inverse_surface(rgb(0xDD, 0xDD, 0xD9));
    ui.set_theme_inverse_on_surface(rgb(0xF4, 0xF4, 0xF0));
    ui.set_theme_inverse_primary(rgb(0x2D, 0x6A, 0x4F));
    ui.set_theme_accent_gradient_start(rgb(0x2D, 0x6A, 0x4F));
    ui.set_theme_accent_gradient_end(rgb(0x2B, 0x5E, 0x47));
    ui.set_theme_dark(false);
    ui.set_theme_primary_hex("#2D6A4F".into());
    ui.set_theme_background_hex("#FAFAF7".into());
    ui.set_theme_surface_hex("#F1F1EC".into());
    ui.set_theme_text_hex("#1F1F1F".into());
    ui.set_theme_secondary_hex("#1F1F1FB8".into());
    ui.set_theme_secondary_raw("auto".into());
}

fn apply_midnight_theme(ui: &AppWindow) {
    ui.set_theme_background(rgb(0x0A, 0x10, 0x20));
    ui.set_theme_surface(rgb(0x12, 0x1A, 0x2E));
    ui.set_theme_surface_variant(rgb(0x34, 0x3C, 0x4E));
    ui.set_theme_surface_bright(rgb(0x29, 0x30, 0x44));
    ui.set_theme_surface_dim(rgb(0x0A, 0x10, 0x20));
    ui.set_theme_surface_container_lowest(rgb(0x0A, 0x10, 0x20));
    ui.set_theme_surface_container_low(rgb(0x16, 0x1E, 0x33));
    ui.set_theme_surface_container(rgb(0x1B, 0x23, 0x3A));
    ui.set_theme_surface_container_high(rgb(0x20, 0x29, 0x42));
    ui.set_theme_surface_container_highest(rgb(0x29, 0x33, 0x4E));
    ui.set_theme_primary(rgb(0x4C, 0x8D, 0xFF));
    ui.set_theme_on_primary(rgb(0x1B, 0x1B, 0x1F));
    ui.set_theme_primary_container(rgb(0x1A, 0x2E, 0x56));
    ui.set_theme_on_primary_container(rgb(0xE8, 0xEE, 0xF9));
    ui.set_theme_secondary(rgb(0x4C, 0x8D, 0xFF));
    ui.set_theme_on_secondary(rgb(0x1B, 0x1B, 0x1F));
    ui.set_theme_secondary_container(rgb(0x17, 0x27, 0x4A));
    ui.set_theme_on_secondary_container(rgb(0xE8, 0xEE, 0xF9));
    ui.set_theme_tertiary(rgb(0x4C, 0x8D, 0xFF));
    ui.set_theme_on_tertiary(rgb(0x1B, 0x1B, 0x1F));
    ui.set_theme_tertiary_container(rgb(0x17, 0x27, 0x4A));
    ui.set_theme_on_tertiary_container(rgb(0xE8, 0xEE, 0xF9));
    ui.set_theme_text(rgb(0xE8, 0xEE, 0xF9));
    ui.set_theme_on_background(rgb(0xE8, 0xEE, 0xF9));
    ui.set_theme_on_surface(rgb(0xE8, 0xEE, 0xF9));
    ui.set_theme_on_surface_variant(argb(0xB8, 0xE8, 0xEE, 0xF9));
    ui.set_theme_outline(argb(0x8C, 0xE8, 0xEE, 0xF9));
    ui.set_theme_outline_variant(argb(0x4D, 0xE8, 0xEE, 0xF9));
    ui.set_theme_accent_gradient_start(rgb(0x4C, 0x8D, 0xFF));
    ui.set_theme_accent_gradient_end(rgb(0x65, 0x9C, 0xF4));
    ui.set_theme_dark(true);
    ui.set_theme_primary_hex("#4C8DFF".into());
    ui.set_theme_background_hex("#0A1020".into());
    ui.set_theme_surface_hex("#121A2E".into());
    ui.set_theme_text_hex("#E8EEF9".into());
    ui.set_theme_secondary_hex("#E8EEF9B8".into());
    ui.set_theme_secondary_raw("auto".into());
}

fn save_evidence(shot: &slint::SharedPixelBuffer<Rgba8Pixel>, name: &str) {
    let Ok(dir) = std::env::var("AIRA_THEME_SNAPSHOT_DIR") else {
        return;
    };
    let path = std::path::Path::new(&dir).join(name);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    write_png(
        path.to_str().unwrap(),
        shot.width(),
        shot.height(),
        shot.as_slice(),
    )
    .expect("write PNG evidence");
}

fn is_pink(c: (u8, u8, u8)) -> bool {
    c.0 > 215 && (c.0 as i32 - c.1 as i32) > 20 && (150..=230).contains(&c.1) && c.2 > 170
}

fn is_green(c: (u8, u8, u8)) -> bool {
    c.0 < 100 && (70..=150).contains(&c.1) && c.2 < 130 && c.1 > c.0 + 20
}

fn is_blue(c: (u8, u8, u8)) -> bool {
    c.2 > 180 && (90..=190).contains(&c.1) && c.0 < 140 && c.2 > c.0 + 50
}

fn scenario_rail_logo_recolors_with_theme_and_cutout_shows_rail_surface() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.set_home_chips(ModelRc::new(VecModel::from(vec![
        aira_ui::GenreChip {
            id: "All".into(),
            name: "All".into(),
        },
        aira_ui::GenreChip {
            id: "Focus".into(),
            name: "Focus".into(),
        },
    ])));
    ui.set_home_chip_id("All".into());
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    advance(320);

    // Rail logo circle: 48 px at x=16..64, y=16..64; AppLogo mask 32 px at 24..56.
    let logo = |shot: &slint::SharedPixelBuffer<Rgba8Pixel>| {
        count_in_rect(shot, 20, 20, 60, 60, |c| {
            // Ignore anti-aliased neutral edges.
            (c.0 as i32 - c.1 as i32).abs() > 12 || (c.2 as i32 - c.1 as i32).abs() > 12
        })
    };
    let dark = snapshot(&ui);
    save_evidence(&dark, "rail-home-graphite.png");
    let dark_pink = count_in_rect(&dark, 20, 20, 60, 60, is_pink);
    assert!(
        dark_pink > 120,
        "Graphite rail logo should be primary pink, got {dark_pink} coloured px"
    );
    assert!(logo(&dark) > 100);
    // Cut-out face (mask pixel 256,300 -> logo 32 px offset) shows the rail circle surface.
    let face = px(&dark, 40, 42);
    assert!(
        close_rgb((face.0, face.1, face.2), (0x2C, 0x2B, 0x33), 6),
        "Graphite logo face must be a transparent cut-out showing surfaceVariant, got {:?}",
        face
    );

    // Runtime switch to the light Paper preset: logo turns dark green, face shows Paper surface.
    apply_paper_theme(&ui);
    advance(160);
    let paper = snapshot(&ui);
    save_evidence(&paper, "rail-home-paper.png");
    let paper_pink = count_in_rect(&paper, 20, 20, 60, 60, is_pink);
    let paper_green = count_in_rect(&paper, 20, 20, 60, 60, is_green);
    assert_eq!(
        paper_pink, 0,
        "no stale brand-pink pixels after switching to Paper"
    );
    assert!(
        paper_green > 120,
        "Paper rail logo should be tinted #2D6A4F, got {paper_green} green px"
    );
    let face = px(&paper, 40, 42);
    assert!(
        close_rgb((face.0, face.1, face.2), (0xCF, 0xCF, 0xCB), 6),
        "Paper logo cut-out should show Paper surfaceVariant, got {:?}",
        face
    );

    // Logged-in state keeps the same themed rail mark (avatar lives in the Home top bar).
    ui.set_account_logged_in(true);
    ui.set_account_name("Test Listener".into());
    ui.set_account_initials("TL".into());
    advance(160);
    let logged_in = snapshot(&ui);
    let green_logged_in = count_in_rect(&logged_in, 20, 20, 60, 60, is_green);
    assert!(
        green_logged_in > 120,
        "logged-in Paper rail logo should stay themed"
    );
    assert_eq!(count_in_rect(&logged_in, 20, 20, 60, 60, is_pink), 0);
    ui.set_account_logged_in(false);

    // Runtime switch to Midnight (custom-accent dark): logo turns blue, no pink remains.
    apply_midnight_theme(&ui);
    advance(160);
    let midnight = snapshot(&ui);
    save_evidence(&midnight, "rail-home-midnight.png");
    let blue = count_in_rect(&midnight, 20, 20, 60, 60, is_blue);
    let pink = count_in_rect(&midnight, 20, 20, 60, 60, is_pink);
    assert!(
        blue > 120,
        "Midnight rail logo should be tinted #4C8DFF, got {blue} blue px"
    );
    assert_eq!(pink, 0, "no stale pink logo pixels on Midnight");
    let face = px(&midnight, 40, 42);
    assert!(
        close_rgb((face.0, face.1, face.2), (0x34, 0x3C, 0x4E), 6),
        "Midnight logo cut-out should show Midnight surfaceVariant, got {:?}",
        face
    );
}

fn scenario_track_cover_placeholders_are_themed_and_follow_runtime_switches() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("detail".into());
    ui.set_detail_kind("local".into());
    ui.set_detail_title("Mix".into());
    ui.set_detail_subtitle("1 track".into());
    ui.set_detail_description("desc".into());
    ui.set_detail_cover(Image::default());
    ui.set_detail_tracks(ModelRc::new(VecModel::from(vec![CardItem {
        id: "t1".into(),
        title: "Track".into(),
        subtitle: "Artist".into(),
        artists: "Artist".into(),
        cover: Image::default(),
        is_round: false,
        liked: false,
        disliked: false,
    }])));
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    advance(360);

    // Detail hero 240 px cover at page x=80+(1200-240)/2=560, y=72; AppLogo 136 px at 612..748,
    // 124..260. Star pixel at mask (256,100) and cut-out pixel at mask (256,300).
    let dark = snapshot(&ui);
    save_evidence(&dark, "track-placeholder-graphite.png");
    let star = px(&dark, 680, 151);
    assert!(
        close_rgb((star.0, star.1, star.2), (0xFD, 0xC5, 0xE2), 10),
        "Graphite track placeholder should be primary pink at ({star:?})"
    );
    let cutout = px(&dark, 680, 203);
    assert!(
        close_rgb((cutout.0, cutout.1, cutout.2), (0x06, 0x05, 0x0F), 6),
        "Graphite placeholder cut-out should show the cover surface token, got {cutout:?}"
    );

    apply_paper_theme(&ui);
    advance(160);
    let paper = snapshot(&ui);
    save_evidence(&paper, "track-placeholder-paper.png");
    let star = px(&paper, 680, 151);
    assert!(
        close_rgb((star.0, star.1, star.2), (0x2D, 0x6A, 0x4F), 12),
        "Paper track placeholder should be tinted with the Paper accent, got {star:?}"
    );
    let cutout = px(&paper, 680, 203);
    assert!(
        close_rgb((cutout.0, cutout.1, cutout.2), (0xF1, 0xF1, 0xEC), 6),
        "Paper placeholder cut-out should show Paper surface, got {cutout:?}"
    );
}

fn fx_models(
    speed_active: &[&str],
    tone_active: &[&str],
) -> (ModelRc<RemixEffectItem>, ModelRc<RemixEffectItem>) {
    let mk = |ids: &[&str], active: &[&str]| {
        ModelRc::new(VecModel::from(
            ids.iter()
                .map(|id| RemixEffectItem {
                    id: (*id).into(),
                    label: (*id).into(),
                    active: active.contains(id),
                })
                .collect::<Vec<_>>(),
        ))
    };
    (
        mk(&["slowed", "sped-up", "nightcore"], speed_active),
        mk(&["reverb", "8d-audio", "vaporwave"], tone_active),
    )
}

fn scenario_filter_chips_and_sound_remix_popover_use_theme_tokens() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.set_now_title("Midnight City".into());
    ui.set_now_subtitle("M83".into());
    ui.set_now_track_id("track-theme-chips".into());
    let (speed, tone) = fx_models(&[], &[]);
    ui.set_remix_speed_effects(speed);
    ui.set_remix_tone_effects(tone);
    ui.set_eq_enabled(true);
    ui.set_eq_preset("Rock".into());
    ui.set_show_speed_sheet(true);
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    advance(320);

    // Popover card at x=644,y=6: panel surface, inner cards background token.
    let dark = snapshot(&ui);
    save_evidence(&dark, "fx-popover-graphite.png");
    let panel = px(&dark, 660, 30);
    assert!(
        close_rgb((panel.0, panel.1, panel.2), (0x06, 0x05, 0x0F), 4),
        "Graphite popover panel should use Theme.surface (#06050F), got {panel:?}"
    );
    assert!(
        !close_rgb((panel.0, panel.1, panel.2), (0x1B, 0x1A, 0x23), 3),
        "Graphite popover must no longer use neutral surface-container-high (#1B1A23)"
    );
    let card = px(&dark, 665, 80);
    assert!(
        close_rgb((card.0, card.1, card.2), (0x0F, 0x0E, 0x27), 5),
        "Graphite popover inner cards should use Theme.background (#0F0E27), got {card:?}"
    );
    // Inactive EQ filter chip "Flat" (preset Rock selected): fill = Theme.surface, not grey.
    let chip = px(&dark, 680, 399);
    assert!(
        close_rgb((chip.0, chip.1, chip.2), (0x06, 0x05, 0x0F), 5),
        "inactive FilterChip should use Theme.surface in Graphite, got {chip:?}"
    );
    // Inactive RemixChip ("slowed") in the Sound & remix row: same surface token.
    let remix_chip = px(&dark, 680, 238);
    assert!(
        close_rgb(
            (remix_chip.0, remix_chip.1, remix_chip.2),
            (0x06, 0x05, 0x0F),
            5
        ),
        "inactive RemixChip should use Theme.surface in Graphite, got {remix_chip:?}"
    );

    // Selected EQ chip uses primary/onPrimary (old ElevatedFilterChip selected style).
    ui.set_eq_preset("Flat".into());
    advance(220);
    let selected = snapshot(&ui);
    let chip = px(&selected, 680, 399);
    assert!(
        close_rgb((chip.0, chip.1, chip.2), (0xFD, 0xC5, 0xE2), 8),
        "selected FilterChip should be filled with Theme.primary, got {chip:?}"
    );

    // Runtime switch to Paper: panel/card/chip colours follow the light theme.
    ui.set_eq_preset("Rock".into());
    apply_paper_theme(&ui);
    advance(260);
    let paper = snapshot(&ui);
    save_evidence(&paper, "fx-popover-paper.png");
    let panel = px(&paper, 660, 30);
    assert!(
        close_rgb((panel.0, panel.1, panel.2), (0xF1, 0xF1, 0xEC), 5),
        "Paper popover panel should use Paper surface #F1F1EC, got {panel:?}"
    );
    let card = px(&paper, 665, 80);
    assert!(
        close_rgb((card.0, card.1, card.2), (0xFA, 0xFA, 0xF7), 5),
        "Paper popover card should use Paper background #FAFAF7, got {card:?}"
    );
    let chip = px(&paper, 680, 399);
    assert!(
        close_rgb((chip.0, chip.1, chip.2), (0xF1, 0xF1, 0xEC), 5),
        "inactive FilterChip should use Paper surface #F1F1EC, got {chip:?}"
    );
    assert!(
        !close_rgb((chip.0, chip.1, chip.2), (0xDE, 0xDE, 0xDA), 3),
        "inactive FilterChip must not use the grey surface-container-high (#DEDEDA) on Paper"
    );
}

fn parse_test_hex(text: &str) -> Option<(u8, u8, u8)> {
    let s = text.trim().trim_start_matches('#');
    if s.len() != 6 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(s, 16).ok()?;
    Some((
        ((n >> 16) & 0xFF) as u8,
        ((n >> 8) & 0xFF) as u8,
        (n & 0xFF) as u8,
    ))
}

fn hsv_test(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = ((h % 360.0) + 360.0) % 360.0;
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    let ch = |v: f32| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (ch(r), ch(g), ch(b))
}

fn primary_button_center(
    shot: &slint::SharedPixelBuffer<Rgba8Pixel>,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    color: (u8, u8, u8),
) -> Option<(u32, u32)> {
    let mut rows: Vec<(u32, u32, u32)> = Vec::new(); // y, minx, maxx
    for y in y0..y1 {
        let mut minx = u32::MAX;
        let mut maxx = 0u32;
        let mut count = 0u32;
        for x in x0..x1 {
            let p = px(shot, x, y);
            if close_rgb((p.0, p.1, p.2), color, 14) {
                minx = minx.min(x);
                maxx = maxx.max(x);
                count += 1;
            }
        }
        if count >= 60 {
            rows.push((y, minx, maxx));
        }
    }
    if rows.is_empty() {
        return None;
    }
    let top = rows.first().unwrap().0;
    let bottom = rows.last().unwrap().0;
    let min_x = rows.iter().map(|r| r.1).min().unwrap();
    let max_x = rows.iter().map(|r| r.2).max().unwrap();
    Some(((min_x + max_x) / 2, (top + bottom) / 2))
}

fn scenario_color_dialog_supports_hsv_sliders_hex_validation_and_eyedropper() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    advance(120);

    let events = Rc::new(RefCell::new(Vec::<String>::new()));
    let hsv_calls = Rc::new(RefCell::new(Vec::<(f32, f32, f32)>::new()));
    let theme_sets = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    let eyedropper_clicks = Rc::new(RefCell::new(0u32));

    {
        let events = events.clone();
        let weak = ui.as_weak();
        ui.on_color_dialog_init(move |section| {
            events.borrow_mut().push(format!("init:{section}"));
            if let Some(ui) = weak.upgrade() {
                ui.set_dlg_input("#FDC5E2".into());
                ui.set_dlg_color_h(328.93);
                ui.set_dlg_color_s(0.2213);
                ui.set_dlg_color_v(0.9922);
                ui.set_dlg_color_preview(rgb(0xFD, 0xC5, 0xE2));
                ui.set_dlg_color_valid(true);
            }
        });
    }
    {
        let events = events.clone();
        let weak = ui.as_weak();
        ui.on_color_dialog_hex_edited(move |text| {
            events.borrow_mut().push(format!("hex:{text}"));
            if let Some(ui) = weak.upgrade() {
                if let Some((r, g, b)) = parse_test_hex(text.as_str()) {
                    ui.set_dlg_color_preview(rgb(r, g, b));
                    ui.set_dlg_color_valid(true);
                } else {
                    ui.set_dlg_color_valid(false);
                }
            }
        });
    }
    {
        let hsv_calls = hsv_calls.clone();
        let weak = ui.as_weak();
        ui.on_color_dialog_hsv(move |h, s, v| {
            hsv_calls.borrow_mut().push((h, s, v));
            if let Some(ui) = weak.upgrade() {
                let (r, g, b) = hsv_test(h, s, v);
                ui.set_dlg_input(format!("#{r:02X}{g:02X}{b:02X}").into());
                ui.set_dlg_color_preview(rgb(r, g, b));
                ui.set_dlg_color_valid(true);
            }
        });
    }
    {
        let theme_sets = theme_sets.clone();
        let weak = ui.as_weak();
        ui.on_theme_color_set(move |section, value| {
            theme_sets
                .borrow_mut()
                .push((section.to_string(), value.to_string()));
            if let Some(ui) = weak.upgrade() {
                ui.set_dlg_visible(false);
            }
        });
    }
    {
        let eyedropper_clicks = eyedropper_clicks.clone();
        ui.on_color_dialog_eyedropper(move || *eyedropper_clicks.borrow_mut() += 1);
    }

    ui.invoke_open_color_dialog("primary".into(), "Accent color".into());
    advance(120);
    assert!(ui.get_dlg_visible());
    assert_eq!(ui.get_dlg_kind().as_str(), "color");
    assert_eq!(ui.get_dlg_input().as_str(), "#FDC5E2");
    assert!(events.borrow().iter().any(|e| e == "init:primary"));

    let panel_x = (1280 - 480) / 2; // 400
    let panel_y = (800 - 420) / 2; // 190
    let content_x = panel_x + 20; // 420
    let shot = snapshot(&ui);
    save_evidence(&shot, "color-dialog-graphite.png");

    // Panel uses Theme.surface; live swatch shows the draft pink.
    let panel = px(&shot, panel_x as u32 + 474, panel_y as u32 + 200);
    assert!(
        close_rgb((panel.0, panel.1, panel.2), (0x06, 0x05, 0x0F), 5),
        "color dialog panel should use Theme.surface, got {panel:?}"
    );
    let mut swatch_top = u32::MAX;
    let mut swatch_bottom = 0u32;
    for y in (panel_y as u32)..(panel_y as u32 + 210) {
        for x in (content_x as u32)..(content_x as u32 + 50) {
            let p = px(&shot, x, y);
            if close_rgb((p.0, p.1, p.2), (0xFD, 0xC5, 0xE2), 14) {
                swatch_top = swatch_top.min(y);
                swatch_bottom = swatch_bottom.max(y);
            }
        }
    }
    assert!(
        swatch_top < swatch_bottom,
        "live color swatch must render the draft color"
    );
    let swatch_center_y = ((swatch_top + swatch_bottom) / 2) as f32;

    // Locate the hue gradient track (pure red at the left edge) and verify HSV sliders render.
    let mut hue_track_rows = Vec::new();
    for y in (panel_y as u32 + 90)..(panel_y as u32 + 380) {
        let p = px(&shot, content_x as u32 + 8, y);
        if p.0 > 200 && p.1 < 70 && p.2 < 70 {
            hue_track_rows.push(y);
        }
    }
    assert!(
        hue_track_rows.len() >= 4,
        "hue gradient slider track not found in rendered dialog: {hue_track_rows:?}"
    );
    let hue_track_center = (hue_track_rows.first().unwrap() + hue_track_rows.last().unwrap()) / 2;
    let sat_track_y = hue_track_center + 52;
    let bright_track_left = px(&shot, content_x as u32 + 8, hue_track_center + 104);
    assert!(
        bright_track_left.0 < 30 && bright_track_left.1 < 30 && bright_track_left.2 < 30,
        "brightness gradient should start black, got {bright_track_left:?}"
    );

    // Drag/click the saturation slider at 75%: callback emits (h, 0.75, v) and updates HEX.
    click(&ui, content_x as f32 + 440.0 * 0.75, sat_track_y as f32);
    let last = *hsv_calls
        .borrow()
        .last()
        .expect("saturation slider emits color-dialog-hsv");
    assert!((last.0 - 328.93).abs() < 1.5, "hue preserved: {last:?}");
    assert!(
        (last.1 - 0.75).abs() < 0.06,
        "saturation follows click x: {last:?}"
    );
    assert!((last.2 - 0.9922).abs() < 0.03, "value preserved: {last:?}");
    assert!(
        ui.get_dlg_input().as_str().starts_with('#') && ui.get_dlg_input().len() == 7,
        "slider updates HEX field: {}",
        ui.get_dlg_input()
    );

    // Eyedropper button sits below the brightness slider; click emits the callback.
    let eyedropper_y = hue_track_center + 152;
    click(&ui, content_x as f32 + 220.0, eyedropper_y as f32);
    assert_eq!(
        *eyedropper_clicks.borrow(),
        1,
        "Eyedropper button calls color-dialog-eyedropper"
    );

    // Type an invalid HEX: error state blocks Done and keeps the dialog open.
    click(&ui, content_x as f32 + 150.0, swatch_center_y);
    select_all(&ui);
    typ(&ui, "zzz");
    advance(80);
    assert_eq!(ui.get_dlg_input().as_str(), "zzz");
    assert!(!ui.get_dlg_color_valid(), "invalid HEX disables confirm");
    let invalid_shot = snapshot(&ui);
    save_evidence(&invalid_shot, "color-dialog-invalid-hex.png");
    let done = primary_button_center(
        &invalid_shot,
        (panel_x + 480 - 20 - 130) as u32,
        panel_y as u32 + 150,
        (panel_x + 480 - 20) as u32,
        (panel_y + 420) as u32 - 8,
        (0xFD, 0xC5, 0xE2),
    );
    if let Some((dx, dy)) = done {
        click(&ui, dx as f32, dy as f32);
    } else {
        click(
            &ui,
            (panel_x + 480 - 20 - 56) as f32,
            (panel_y + 420 - 14 - 22) as f32,
        );
    }
    assert!(
        theme_sets.borrow().is_empty(),
        "invalid HEX must not confirm/apply"
    );
    assert!(ui.get_dlg_visible(), "dialog stays open on invalid HEX");

    // Correct the HEX by typing a new value and confirm with Done.
    click(&ui, content_x as f32 + 150.0, swatch_center_y);
    select_all(&ui);
    typ(&ui, "#4C8DFF");
    advance(80);
    assert_eq!(ui.get_dlg_input().as_str(), "#4C8DFF");
    assert!(ui.get_dlg_color_valid());
    let valid_shot = snapshot(&ui);
    save_evidence(&valid_shot, "color-dialog-valid-hex.png");
    let done = primary_button_center(
        &valid_shot,
        (panel_x + 480 - 20 - 130) as u32,
        panel_y as u32 + 150,
        (panel_x + 480 - 20) as u32,
        (panel_y + 420) as u32 - 8,
        (0xFD, 0xC5, 0xE2),
    )
    .expect("primary Done button with filled pink background");
    click(&ui, done.0 as f32, done.1 as f32);
    assert_eq!(
        *theme_sets.borrow(),
        vec![("primary".to_string(), "#4C8DFF".to_string())],
        "Done emits theme-color-set with the active section and typed HEX"
    );
    assert!(!ui.get_dlg_visible(), "confirm closes the dialog");

    // Paper theme: dialog panel/swatch follow the light theme.
    apply_paper_theme(&ui);
    advance(100);
    ui.invoke_open_color_dialog("primary".into(), "Accent color".into());
    advance(140);
    let paper_shot = snapshot(&ui);
    save_evidence(&paper_shot, "color-dialog-paper.png");
    let panel = px(&paper_shot, panel_x as u32 + 474, panel_y as u32 + 200);
    assert!(
        close_rgb((panel.0, panel.1, panel.2), (0xF1, 0xF1, 0xEC), 5),
        "Paper color dialog panel should use Paper surface #F1F1EC, got {panel:?}"
    );
}

fn scenario_local_playlist_order_control_moved_to_local_playlists_header() {
    let src = include_str!("../ui/app.slint");
    assert!(
        !src.contains("title: @tr(\"Local playlist order\")"),
        "Settings must no longer expose the local playlist order row"
    );
    assert!(
        !src.contains("subtitle: root.local-playlist-filter-label"),
        "old Settings row subtitle must be gone"
    );
    assert!(
        src.contains("root.open-local-playlist-order-dialog()"),
        "Local playlists header control opens the order dialog"
    );

    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("library".into());
    ui.set_library_tab("local".into());
    ui.set_local_playlist_filter_label("Older first".into());
    ui.set_local_playlists(ModelRc::new(VecModel::from(vec![CardItem {
        id: "1".into(),
        title: "Road trip".into(),
        subtitle: "2 tracks".into(),
        artists: "".into(),
        cover: Image::default(),
        is_round: false,
        liked: false,
        disliked: false,
    }])));
    let changes = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    {
        let changes = changes.clone();
        let weak = ui.as_weak();
        ui.on_setting_changed(move |section, value| {
            changes
                .borrow_mut()
                .push((section.to_string(), value.to_string()));
            if let Some(ui) = weak.upgrade() {
                if section.as_str() == "local-playlist-filter" {
                    ui.set_local_playlist_filter_label(value);
                    ui.set_dlg_visible(false);
                }
            }
        });
    }
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    advance(320);
    let shot = snapshot(&ui);
    save_evidence(&shot, "local-playlists-header-order.png");

    // Header order pill sits at the right edge of the Your Local Playlists heading row.
    click(&ui, 1200.0, 128.0);
    advance(120);
    assert!(
        ui.get_dlg_visible(),
        "clicking the Local playlists order pill opens a dialog"
    );
    assert_eq!(ui.get_dlg_kind().as_str(), "select");
    assert_eq!(ui.get_dlg_section().as_str(), "local-playlist-filter");
    assert_eq!(ui.get_dlg_options().row_count(), 4);
    assert_eq!(
        ui.get_dlg_options().row_data(0).unwrap().value.as_str(),
        "Older first"
    );
    assert_eq!(
        ui.get_dlg_options().row_data(2).unwrap().value.as_str(),
        "Title"
    );
    advance(160);
    let dialog_shot = snapshot(&ui);
    save_evidence(&dialog_shot, "local-playlists-order-dialog.png");

    // Select "Title" (3rd option) and confirm with the primary button.
    // Select dialog: height = 132 + 4*48 + 64 = 388 -> y=206; title 18px top pad 18; options
    // start below title/message; 3rd row centre is discovered from the rendered dialog.
    let dialog_y = (800 - 388) / 2;
    // Old generic select dialog options are ThemeOptionRow instances; click the 3rd row region.
    // Derive its centre from the standard layout (title ~25 + spacing 12 + 2 rows).
    let title_row_y = dialog_y + 18 + 25 + 12 + 2 * 48 + 24;
    click(&ui, 640.0, title_row_y as f32);
    assert_eq!(
        ui.get_dlg_selected().as_str(),
        "Title",
        "clicking the 3rd option selects Title"
    );
    let after_select = snapshot(&ui);
    let primary = primary_button_center(
        &after_select,
        (640 - 240 + 20) as u32,
        dialog_y as u32 + 100,
        (640 + 240 - 20) as u32,
        (dialog_y + 388 - 8) as u32,
        (0xFD, 0xC5, 0xE2),
    )
    .expect("select dialog OK button");
    click(&ui, primary.0 as f32, primary.1 as f32);
    assert_eq!(
        *changes.borrow(),
        vec![("local-playlist-filter".to_string(), "Title".to_string())],
        "confirming the order dialog persists via setting-changed(local-playlist-filter, Title)"
    );
}


#[test]
fn theme_picker_headless_suite() {
    // libtest runs each #[test] on its own thread but the Slint testing platform is bound to
    // the thread that installed it, so all scenarios run sequentially in one test.
    backend();
    scenario_rail_logo_recolors_with_theme_and_cutout_shows_rail_surface();
    scenario_track_cover_placeholders_are_themed_and_follow_runtime_switches();
    scenario_filter_chips_and_sound_remix_popover_use_theme_tokens();
    scenario_color_dialog_supports_hsv_sliders_hex_validation_and_eyedropper();
    scenario_local_playlist_order_control_moved_to_local_playlists_header();
}

// ---- Minimal dependency-free PNG writer (uncompressed DEFLATE) for evidence ----

fn write_png(path: &str, width: u32, height: u32, rgba: &[Rgba8Pixel]) -> std::io::Result<()> {
    let row_bytes = width as usize * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0u8);
        for px in &rgba[y * width as usize..(y + 1) * width as usize] {
            raw.extend_from_slice(&[px.r, px.g, px.b, px.a]);
        }
    }
    let mut zlib = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 16);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let mut chunks = raw.chunks(65535).peekable();
    if raw.is_empty() {
        zlib.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        let final_block = chunks.peek().is_none();
        zlib.push(if final_block { 0x01 } else { 0x00 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png)
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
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
