//! Headless Theme Studio checks (Slint testing backend + Skia software rasterizer):
//! * Settings > Theme row opens the dedicated Theme Studio page with Back arrow + title and
//!   Themes / Wallpaper tabs; Back returns to Settings; inline theme controls are gone from
//!   Settings;
//! * gallery cards render a mini Aira mockup + the 4-zone Background/Surface/Accent/Text strip
//!   from the card colours and emit `studio-preset-selected`;
//! * editor rows (`ThemeTokenRowView`) and the Opacity group sliders stay inside the window,
//!   are ordered without overlapping/clipping, and wire eyedropper / dropper / recent / group /
//!   opacity callbacks;
//! * the live preview mockup renders draft colours and per-element opacity as background-only
//!   alpha (cards + dialog sample), independent from the runtime Theme.
//!
//! Run with: `cargo test -p aira-ui --offline --test theme_studio`

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use aira_ui::{AppWindow, RecentColor, ThemePresetCard, ThemeTokenRow};
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc, VecModel};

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

fn advance(ms: u64) {
    let steps = (ms / 16).max(1);
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis((ms / steps).max(1)));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(20);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(40);
}

type Px = (u8, u8, u8, u8);

fn snapshot(ui: &AppWindow) -> (u32, u32, Vec<Px>) {
    let snap = ui.window().take_snapshot().expect("render snapshot");
    let px = snap
        .as_slice()
        .iter()
        .map(|p| (p.r, p.g, p.b, p.a))
        .collect();
    (snap.width(), snap.height(), px)
}

fn at(px: &[Px], w: u32, x: u32, y: u32) -> (u8, u8, u8) {
    let p = px[(y * w + x) as usize];
    (p.0, p.1, p.2)
}

fn close_rgb(actual: (u8, u8, u8), expected: (u8, u8, u8), tol: i32) -> bool {
    (actual.0 as i32 - expected.0 as i32).abs() <= tol
        && (actual.1 as i32 - expected.1 as i32).abs() <= tol
        && (actual.2 as i32 - expected.2 as i32).abs() <= tol
}

fn rgb(r: u8, g: u8, b: u8) -> slint::Color {
    slint::Color::from_rgb_u8(r, g, b)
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

struct RectF {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

fn button_by_label(ui: &AppWindow, label: &str) -> Option<RectF> {
    button_by_any(ui, &[label])
}

/// The bundled RU catalog is auto-selected on Russian systems, so look up controls by their
/// English msgid or Russian translation.
fn button_by_any(ui: &AppWindow, labels: &[&str]) -> Option<RectF> {
    buttons(ui)
        .into_iter()
        .find(|(label, _)| labels.iter().any(|want| *want == label.as_str()))
        .map(|(_, r)| r)
}

fn buttons(ui: &AppWindow) -> Vec<(String, RectF)> {
    ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::Button)
        .find_all()
        .into_iter()
        .map(|h| {
            let p = h.absolute_position();
            let s = h.size();
            (
                h.accessible_label().unwrap_or_default().to_string(),
                RectF {
                    x: p.x as f32,
                    y: p.y as f32,
                    w: s.width as f32,
                    h: s.height as f32,
                },
            )
        })
        .filter(|(_, r)| r.w > 0.0 && r.h > 0.0)
        .collect()
}

fn sliders(ui: &AppWindow) -> Vec<(String, RectF)> {
    ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::Slider)
        .find_all()
        .into_iter()
        .map(|h| {
            let p = h.absolute_position();
            let s = h.size();
            (
                h.accessible_label().unwrap_or_default().to_string(),
                RectF {
                    x: p.x as f32,
                    y: p.y as f32,
                    w: s.width as f32,
                    h: s.height as f32,
                },
            )
        })
        .filter(|(_, r)| r.w > 0.0 && r.h > 0.0)
        .collect()
}

fn assert_buttons_inside_window_and_non_overlapping(ui: &AppWindow, width: f32, height: f32) {
    let all = buttons(ui);
    assert!(
        !all.is_empty(),
        "expected accessible buttons on the Studio page"
    );
    for (label, r) in &all {
        assert!(
            r.x >= -1.0 && r.y >= -1.0 && r.x + r.w <= width + 1.0 && r.y + r.h <= height + 1.0,
            "button {label:?} is clipped outside the {width}x{height} window: x={} y={} w={} h={}",
            r.x,
            r.y,
            r.w,
            r.h
        );
    }
    for i in 0..all.len() {
        for j in (i + 1)..all.len() {
            let (la, a) = &all[i];
            let (lb, b) = &all[j];
            let ox = (a.x + a.w).min(b.x + b.w) - a.x.max(b.x);
            let oy = (a.y + a.h).min(b.y + b.h) - a.y.max(b.y);
            assert!(
                !(ox > 1.5 && oy > 1.5),
                "buttons {la:?} and {lb:?} overlap by {ox:.1}x{oy:.1}: {:?}/{:?}",
                (a.x, a.y, a.w, a.h),
                (b.x, b.y, b.w, b.h)
            );
        }
    }
}

fn scenario_settings_entry_and_dedicated_page_navigation() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 1400.0));
    ui.set_active_page("settings".into());
    ui.show().expect("show window");
    settle();

    let opened = Rc::new(RefCell::new(0usize));
    {
        let opened = opened.clone();
        ui.on_studio_opened(move || *opened.borrow_mut() += 1);
    }

    // Settings main list keeps the simple Theme entry and no longer hosts inline colour
    // editors, presets, wallpaper controls, opacity sliders or the theme reset row.
    assert!(button_by_any(&ui, &["Themes", "Темы"]).is_none());
    assert!(button_by_any(&ui, &["Wallpaper", "Обои"]).is_none());
    assert!(
        sliders(&ui).is_empty(),
        "Settings main must not host opacity sliders"
    );
    let src = include_str!("../ui/app.slint");
    // Settings > Theme row and the page Back arrow call the dedicated navigation functions.
    assert!(src.contains("public function open-theme-studio()"));
    assert!(src.contains("root.open-theme-studio();"));
    assert!(src.contains("clicked => { root.close-theme-studio(); }"));
    assert!(src.contains("@tr(\"Back\")"));
    assert!(src.contains("root.studio-opened();"));
    assert!(src.contains("if root.settings-page == \"theme\" && root.studio-tab == \"themes\""));
    assert!(src.contains("if root.settings-page == \"theme\" && root.studio-tab == \"wallpaper\""));
    for removed in [
        "root.show-theme-dialog = true",
        "title: @tr(\"Accent color (HEX)\")",
        "title: @tr(\"Background color (HEX)\")",
        "title: @tr(\"Surface color (HEX)\")",
        "title: @tr(\"Primary text color (HEX)\")",
        "title: @tr(\"Secondary text color (HEX)\")",
        "title: @tr(\"Panel opacity\")",
        "// ---- Theme preset selection dialog ----",
    ] {
        assert!(
            !src.contains(removed),
            "Settings/old dialog still contains {removed:?}"
        );
    }

    // Open the dedicated Theme Studio page through the same public entry the Settings > Theme
    // row invokes.
    ui.invoke_open_theme_studio();
    settle();
    assert_eq!(
        ui.get_settings_page().as_str(),
        "theme",
        "Theme row opens the dedicated Theme Studio page"
    );
    assert_eq!(ui.get_studio_tab().as_str(), "themes");
    assert_eq!(
        *opened.borrow(),
        1,
        "opening Theme Studio notifies the host to refresh models"
    );
    let themes = button_by_any(&ui, &["Themes", "Темы"]).expect("Themes tab button exists");
    let wallpaper =
        button_by_any(&ui, &["Wallpaper", "Обои"]).expect("Wallpaper tab button exists");
    assert!(
        themes.x >= 80.0 && wallpaper.x > themes.x,
        "tabs sit inside the content page"
    );
    assert!(
        themes.y >= 56.0 && themes.y < 110.0,
        "tabs sit below the page title bar"
    );

    // Switch to Wallpaper tab via the real tab button.
    click(
        &ui,
        wallpaper.x + wallpaper.w / 2.0,
        wallpaper.y + wallpaper.h / 2.0,
    );
    settle();
    assert_eq!(ui.get_studio_tab().as_str(), "wallpaper");
    assert!(src.contains("@tr(\"Background image or animated GIF\")"));
    assert!(src.contains("@tr(\"Mirror horizontally\")"));
    assert!(src.contains("@tr(\"Background brightness\")"));
    // Preview alpha from opacity is only applied to backgrounds; token text stays opaque.
    assert!(src.contains(
        "background: root.pv-surface-highest.with-alpha(clamp(root.dialog-opacity, 0.0, 1.0));"
    ));

    // Back arrow in the page title bar returns to the Settings main list.
    let back = button_by_any(&ui, &["Back", "Назад"]).expect("page Back arrow button");
    assert!(
        back.y + back.h <= 60.0,
        "Back arrow sits in the page title bar"
    );
    click(&ui, back.x + back.w / 2.0, back.y + back.h / 2.0);
    settle();
    assert_eq!(
        ui.get_settings_page().as_str(),
        "",
        "Back arrow returns to Settings"
    );
    assert!(button_by_any(&ui, &["Themes", "Темы"]).is_none());
}

fn scenario_gallery_cards_show_preview_and_four_zone_strip() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_show_onboarding(false);
    ui.set_show_login(false);
    ui.set_active_page("settings".into());
    ui.set_settings_page("theme".into());
    ui.set_studio_tab("themes".into());
    ui.set_studio_group("common".into());
    let bg = (0xC0, 0x20, 0x20);
    let surface = (0x20, 0x40, 0xC0);
    let accent = (0x20, 0xB0, 0x40);
    let text = (0xF0, 0xE0, 0x20);
    let cards = vec![
        ThemePresetCard {
            id: "builtin:test".into(),
            name: "Testcard".into(),
            badge: "Built-in".into(),
            builtin: true,
            active: false,
            overridden: false,
            background: rgb(bg.0, bg.1, bg.2),
            surface: rgb(surface.0, surface.1, surface.2),
            surface_low: rgb(0x10, 0x20, 0x60),
            surface_high: rgb(0x30, 0x30, 0x30),
            surface_highest: rgb(0x40, 0x40, 0x40),
            accent: rgb(accent.0, accent.1, accent.2),
            on_accent: rgb(0x10, 0x10, 0x10),
            text: rgb(text.0, text.1, text.2),
            muted: rgb(0xB0, 0xB0, 0xB0),
            outline: rgb(0x80, 0x80, 0x80),
            preview_wallpaper: Image::default(),
            has_wallpaper: false,
            wallpaper_aspect: 16.0 / 9.0,
            wallpaper_fit: "cover".into(),
            wallpaper_scale: 1.0,
            wallpaper_offset_x: 0.0,
            wallpaper_offset_y: 0.0,
            wallpaper_opacity: 0.85,
            dark: true,
        },
        ThemePresetCard {
            id: "custom:mine".into(),
            name: "My Ocean".into(),
            badge: "Custom".into(),
            builtin: false,
            active: true,
            overridden: false,
            background: rgb(0x0B, 0x1D, 0x2A),
            surface: rgb(0x10, 0x2A, 0x3A),
            surface_low: rgb(0x0D, 0x24, 0x32),
            surface_high: rgb(0x1B, 0x3A, 0x4D),
            surface_highest: rgb(0x24, 0x46, 0x5C),
            accent: rgb(0x3E, 0xC6, 0xFF),
            on_accent: rgb(0x08, 0x18, 0x22),
            text: rgb(0xE6, 0xF4, 0xFF),
            muted: rgb(0xB0, 0xC8, 0xD8),
            outline: rgb(0x5A, 0x7A, 0x90),
            preview_wallpaper: Image::default(),
            has_wallpaper: false,
            wallpaper_aspect: 16.0 / 9.0,
            wallpaper_fit: "cover".into(),
            wallpaper_scale: 1.0,
            wallpaper_offset_x: 0.0,
            wallpaper_offset_y: 0.0,
            wallpaper_opacity: 0.85,
            dark: true,
        },
    ];
    ui.set_studio_presets(ModelRc::new(VecModel::from(cards)));
    ui.set_studio_active_id("custom:mine".into());
    ui.set_studio_active_name("My Ocean".into());
    ui.set_studio_active_builtin(false);
    ui.window().set_size(LogicalSize::new(1280.0, 1400.0));
    ui.show().expect("show window");
    settle();

    let selected = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let selected = selected.clone();
        ui.on_studio_preset_selected(move |id| selected.borrow_mut().push(id.to_string()));
    }

    let card = button_by_label(&ui, "Testcard").expect("built-in card button");
    let mine = button_by_label(&ui, "My Ocean").expect("custom card button");
    assert_eq!((card.w, card.h), (204.0, 150.0), "preset card size");
    assert!(
        mine.x > card.x + card.w,
        "custom card follows built-in card"
    );
    assert_buttons_inside_window_and_non_overlapping(&ui, 1280.0, 1400.0);

    let (w, _, px) = snapshot(&ui);
    let card_x = card.x as u32;
    let card_y = card.y as u32;
    // Mini Aira mockup background uses the preset background colour (top-right empty spot).
    let mock_bg = at(&px, w, card_x + 8 + 180, card_y + 8 + 17);
    assert!(
        close_rgb(mock_bg, bg, 6),
        "mini mockup background should use preset background {bg:?}, got {mock_bg:?}"
    );
    // Mockup sidebar uses the preset surface colour.
    let mock_rail = at(&px, w, card_x + 8 + 3, card_y + 8 + 60);
    assert!(
        close_rgb(mock_rail, surface, 4),
        "mini mockup rail should use preset surface {surface:?}, got {mock_rail:?}"
    );
    // 4-zone strip along the bottom: Background / Surface / Accent / Text segments.
    let strip_y = card_y + 135;
    let strip_inside_x0 = card_x + 10;
    let strip_w = 204 - 20;
    let zones = [
        ("Background", bg, 0.11f32),
        ("Surface", surface, 0.36),
        ("Accent", accent, 0.62),
        ("Text", text, 0.86),
    ];
    for (name, expected, frac) in zones {
        let x = strip_inside_x0 + (strip_w as f32 * frac) as u32;
        let got = at(&px, w, x, strip_y);
        assert!(
            close_rgb(got, expected, 5),
            "4-zone strip {name} segment should be {expected:?}, got {got:?} at ({x},{strip_y})"
        );
    }
    // Custom card strip uses its own palette.
    let my_x = mine.x as u32;
    let my_y = mine.y as u32;
    let custom_accent = at(&px, w, my_x + 10 + (184.0 * 0.62) as u32, my_y + 135);
    assert!(
        close_rgb(custom_accent, (0x3E, 0xC6, 0xFF), 5),
        "custom card accent zone uses custom accent, got {custom_accent:?}"
    );
    // Active custom card is highlighted with the runtime primary border.
    let active_border = at(&px, w, my_x + 1, my_y + 75);
    assert!(
        close_rgb(active_border, (0xFD, 0xC5, 0xE2), 12),
        "active preset card border uses primary, got {active_border:?}"
    );

    // Clicking a card emits studio-preset-selected with its id.
    click(&ui, card.x + card.w / 2.0, card.y + card.h / 2.0);
    click(&ui, mine.x + mine.w / 2.0, mine.y + mine.h / 2.0);
    assert_eq!(
        *selected.borrow(),
        vec!["builtin:test".to_string(), "custom:mine".to_string()]
    );
}

fn row(id: &str, label: &str, hex: &str, color: (u8, u8, u8), core: bool) -> ThemeTokenRow {
    ThemeTokenRow {
        id: id.into(),
        group: "common".into(),
        label: label.into(),
        hex: hex.into(),
        swatch: rgb(color.0, color.1, color.2),
        overridden: !core,
        core,
    }
}

fn scenario_editor_rows_opacity_group_live_preview_and_callbacks() {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_show_onboarding(false);
    ui.set_show_login(false);
    ui.set_active_page("settings".into());
    ui.set_settings_page("theme".into());
    ui.set_studio_tab("themes".into());
    ui.set_studio_group("common".into());
    ui.set_studio_group_label("Common".into());
    ui.set_studio_active_name("Test Draft".into());
    ui.set_studio_active_builtin(true);
    ui.set_studio_token_rows(ModelRc::new(VecModel::from(vec![
        row(
            "background",
            "Background",
            "#C02020",
            (0xC0, 0x20, 0x20),
            true,
        ),
        row("surface", "Surface", "#2040C0", (0x20, 0x40, 0xC0), true),
        row("primary", "Accent", "#20B040", (0x20, 0xB0, 0x40), true),
        row("text", "Text", "#F0E020", (0xF0, 0xE0, 0x20), true),
        row(
            "surface_container_high",
            "Surface container high",
            "#123456",
            (0x12, 0x34, 0x56),
            false,
        ),
    ])));
    ui.set_studio_recent(ModelRc::new(VecModel::from(vec![
        RecentColor {
            hex: "#112233".into(),
            swatch: rgb(0x11, 0x22, 0x33),
        },
        RecentColor {
            hex: "#445566".into(),
            swatch: rgb(0x44, 0x55, 0x66),
        },
    ])));
    ui.set_studio_presets(ModelRc::new(VecModel::from(vec![ThemePresetCard {
        id: "builtin:graphite".into(),
        name: "Graphite".into(),
        badge: "Built-in".into(),
        builtin: true,
        active: true,
        overridden: false,
        background: rgb(0x0F, 0x0E, 0x27),
        surface: rgb(0x06, 0x05, 0x0F),
        surface_low: rgb(0x0D, 0x0C, 0x16),
        surface_high: rgb(0x1B, 0x1A, 0x23),
        surface_highest: rgb(0x25, 0x24, 0x2D),
        accent: rgb(0xFD, 0xC5, 0xE2),
        on_accent: rgb(0x1B, 0x1B, 0x1F),
        text: rgb(0xF2, 0xF2, 0xF2),
        muted: rgb(0xF2, 0xF2, 0xB8),
        outline: rgb(0xFF, 0xFF, 0xFF),
        preview_wallpaper: Image::default(),
        has_wallpaper: false,
        wallpaper_aspect: 16.0 / 9.0,
        wallpaper_fit: "cover".into(),
        wallpaper_scale: 1.0,
        wallpaper_offset_x: 0.0,
        wallpaper_offset_y: 0.0,
        wallpaper_opacity: 0.85,
        dark: true,
    }])));
    // Draft preview tokens: red background, green cards at 50%, blue dialog at 50%.
    ui.set_studio_pv_bg(rgb(0xC0, 0x20, 0x20));
    ui.set_studio_pv_surface(rgb(0x20, 0x40, 0xC0));
    ui.set_studio_pv_surface_low(rgb(0x10, 0x20, 0x60));
    ui.set_studio_pv_surface_high(rgb(0x20, 0xB0, 0x40));
    ui.set_studio_pv_surface_highest(rgb(0x20, 0x60, 0xB0));
    ui.set_studio_pv_accent(rgb(0xFD, 0xC5, 0xE2));
    ui.set_studio_pv_on_accent(rgb(0x1B, 0x1B, 0x1F));
    ui.set_studio_pv_text(rgb(0xF2, 0xF2, 0xF2));
    ui.set_studio_pv_muted(rgb(0xB0, 0xB0, 0xB0));
    ui.set_studio_pv_outline(rgb(0x80, 0x80, 0x80));
    ui.set_studio_pv_cards_opacity(0.5);
    ui.set_studio_pv_dialogs_opacity(0.5);
    ui.set_studio_pv_rail_opacity(0.5);
    ui.set_studio_pv_mini_opacity(0.5);
    ui.set_studio_pv_pane_opacity(0.5);
    ui.set_studio_pv_chips_opacity(0.5);
    ui.set_studio_pv_panels_opacity(0.5);
    ui.window().set_size(LogicalSize::new(1280.0, 1500.0));
    ui.show().expect("show window");
    settle();

    let events = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let e = events.clone();
        let w = ui.as_weak();
        ui.on_studio_token_eyedropper(move |token| {
            e.borrow_mut().push(format!("eyedrop:{token}"));
            if let Some(ui) = w.upgrade() {
                ui.set_studio_dropper_target(token);
            }
        });
    }
    {
        let e = events.clone();
        ui.on_studio_dropper_toolbar(move || e.borrow_mut().push("toolbar-dropper".into()));
    }
    {
        let e = events.clone();
        ui.on_studio_recent_clicked(move |hex| e.borrow_mut().push(format!("recent:{hex}")));
    }
    {
        let e = events.clone();
        ui.on_studio_group_changed(move |group| e.borrow_mut().push(format!("group:{group}")));
    }
    {
        let e = events.clone();
        ui.on_panel_opacity_changed(move |panel, v| {
            e.borrow_mut().push(format!("opacity:{panel}:{v:.2}"))
        });
    }
    {
        let e = events.clone();
        ui.on_studio_token_restore(move |token| e.borrow_mut().push(format!("restore:{token}")));
    }

    // ---- No clipped / overlapping rows or buttons in the token editor ----
    assert_buttons_inside_window_and_non_overlapping(&ui, 1280.0, 1500.0);
    let swatch_labels = [
        "Background",
        "Surface",
        "Accent",
        "Text",
        "Surface container high",
    ];
    let mut last_y: Option<f32> = None;
    for label in swatch_labels {
        let b = button_by_label(&ui, label).unwrap_or_else(|| panic!("swatch button {label:?}"));
        assert!(
            (b.w - 26.0).abs() <= 1.0 && (b.h - 26.0).abs() <= 1.0,
            "swatch size {label:?}"
        );
        if let Some(prev) = last_y {
            let delta = b.y - prev;
            assert!(
                (delta - 42.0).abs() <= 1.5,
                "token rows must be stacked at a 42 px pitch without overlap: delta={delta}"
            );
        }
        last_y = Some(b.y);
    }
    // Eyedropper buttons per row + toolbar Dynamic Dropper + recent colours are present and
    // inside the window.
    let all = buttons(&ui);
    let eyedroppers: Vec<_> = all
        .iter()
        .filter(|(l, _)| l == "Eyedropper" || l == "Пипетка")
        .collect();
    assert_eq!(eyedroppers.len(), 5, "one eyedropper button per token row");
    for (_, r) in &eyedroppers {
        assert!(
            r.x >= 80.0 && r.x + r.w <= 1280.0,
            "eyedropper inside window"
        );
    }
    let toolbar = button_by_any(&ui, &["Dynamic Dropper", "Динамическая пипетка"])
        .expect("toolbar dropper button");
    let recent0 = button_by_label(&ui, "#112233").expect("recent colour chip");
    let recent1 = button_by_label(&ui, "#445566").expect("second recent colour chip");
    assert!(
        recent1.x > recent0.x && recent1.y == recent0.y,
        "recent colours in a row"
    );
    assert!(
        toolbar.y + toolbar.h < recent0.y,
        "dropper toolbar sits above the recent colours: toolbar=({},{}) {}x{} recent0=({},{}) {}x{} hover",
        toolbar.x, toolbar.y, toolbar.w, toolbar.h,
        recent0.x, recent0.y, recent0.w, recent0.h
    );

    // Click first row's eyedropper button -> targets "background".
    let e0 = &eyedroppers[0].1;
    click(&ui, e0.x + e0.w / 2.0, e0.y + e0.h / 2.0);
    click(
        &ui,
        toolbar.x + toolbar.w / 2.0,
        toolbar.y + toolbar.h / 2.0,
    );
    click(
        &ui,
        recent0.x + recent0.w / 2.0,
        recent0.y + recent0.h / 2.0,
    );
    click(
        &ui,
        recent1.x + recent1.w / 2.0,
        recent1.y + recent1.h / 2.0,
    );
    advance(80);
    let recorded = events.borrow().clone();
    assert!(
        recorded.contains(&"eyedrop:background".to_string()),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"toolbar-dropper".to_string()),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"recent:#112233".to_string()),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"recent:#445566".to_string()),
        "{recorded:?}"
    );
    assert_eq!(ui.get_studio_dropper_target().as_str(), "background");

    // ---- Live preview mockup: colours + background-only alpha ----
    let (w, _, px) = snapshot(&ui);
    let pv_x = toolbar.x as i32;
    let pv_y = (toolbar.y - 8.0 - 252.0) as i32;
    assert!(
        pv_x >= 500 && pv_x + 344 <= 1280 && pv_y > 300,
        "preview position sane: {pv_x},{pv_y}"
    );
    let dv = vec![
        // Card 1 background below its cover and text, left of the floating dialog.
        (pv_x + 135, pv_y + 180, "cards"),
        // Dialog fill on the right of the cards, clear of the rounded corners and buttons.
        (pv_x + 234, pv_y + 140, "dialogs"),
    ];
    let bg = (0xC0, 0x20, 0x20);
    let expected_cards = blend_over((0x20, 0xB0, 0x40), bg, 0.5);
    let expected_dialog = blend_over((0x20, 0x60, 0xB0), bg, 0.5);
    let card_px = at(&px, w, dv[0].0 as u32, dv[0].1 as u32);
    assert!(
        close_rgb(card_px, expected_cards, 6),
        "preview card background blends 50% over the preview background: got {card_px:?}, expected {expected_cards:?}"
    );
    let dialog_px = at(&px, w, dv[1].0 as u32, dv[1].1 as u32);
    assert!(
        close_rgb(dialog_px, expected_dialog, 6),
        "preview dialog background blends 50% over the preview background: got {dialog_px:?}, expected {expected_dialog:?}"
    );
    // Preview rail (surface blue at 50% over red) and page content outside the preview stay
    // independent: runtime Theme is still the default Graphite background.
    let rail_px = at(&px, w, (pv_x + 3) as u32, (pv_y + 120) as u32);
    let expected_rail = blend_over((0x20, 0x40, 0xC0), bg, 0.5);
    assert!(
        close_rgb(rail_px, expected_rail, 6),
        "preview rail blends 50% surface over background: got {rail_px:?}, expected {expected_rail:?}"
    );
    assert_eq!(
        ui.get_theme_background(),
        slint::Color::from_rgb_u8(0x0F, 0x0E, 0x27),
        "runtime Theme untouched by draft preview"
    );

    // ---- Opacity group: 7 labelled sliders in a non-overlapping column ----
    ui.set_studio_group("opacity".into());
    settle();
    assert_eq!(ui.get_studio_group().as_str(), "opacity");
    let group_btn = button_by_any(&ui, &["Opacity", "Прозрачность"]).expect("Opacity group button");
    click(
        &ui,
        group_btn.x + group_btn.w / 2.0,
        group_btn.y + group_btn.h / 2.0,
    );
    advance(60);
    assert_eq!(ui.get_studio_group().as_str(), "opacity");
    assert!(
        events.borrow().iter().any(|e| e == "group:opacity"),
        "{:?}",
        events.borrow()
    );

    let labels: [[&str; 2]; 7] = [
        ["Left panel opacity", "Прозрачность левой панели"],
        [
            "Bottom player bar opacity",
            "Прозрачность нижней панели плеера",
        ],
        [
            "Right panel opacity (full player)",
            "Прозрачность правой панели в полном плеере",
        ],
        ["Chips opacity", "Прозрачность чипов"],
        ["Cards opacity", "Прозрачность карточек"],
        ["Dialogs opacity", "Прозрачность диалогов"],
        ["Panels opacity", "Прозрачность панелей"],
    ];
    let mut slider_rects = Vec::new();
    for pair in labels {
        let found = sliders(&ui)
            .into_iter()
            .find(|(l, _)| l == pair[0] || l == pair[1])
            .unwrap_or_else(|| panic!("opacity slider {pair:?} not rendered in studio"));
        assert!(
            found.1.w > 120.0,
            "slider {pair:?} spans the row: {}",
            found.1.w
        );
        assert!(
            found.1.x >= 80.0
                && found.1.x + found.1.w <= 1280.0
                && found.1.y > 0.0
                && found.1.y < 1500.0,
            "slider {pair:?} clipped: {:?}",
            (found.1.x, found.1.y, found.1.w, found.1.h)
        );
        slider_rects.push((pair[0], found.1));
    }
    for pair in slider_rects.windows(2) {
        let dy = pair[1].1.y - pair[0].1.y;
        assert!(
            dy >= 30.0,
            "opacity sliders {:?} and {:?} overlap or clip: y delta {dy}",
            pair[0].0,
            pair[1].0
        );
    }
    // Click the Chips opacity slider at its midpoint -> ~0.65 normalized.
    let chips = &slider_rects[3].1;
    click(&ui, chips.x + chips.w * 0.5, chips.y + chips.h / 2.0);
    advance(60);
    assert!(
        events
            .borrow()
            .iter()
            .any(|e| e.starts_with("opacity:chips:") && !e.ends_with(":0.00")),
        "chips opacity slider emits panel-opacity-changed: {:?}",
        events.borrow()
    );
    // Restore button on the first token row is wired through the source (TextButton rows).
    let src = include_str!("../ui/app.slint");
    for needle in [
        "root.studio-tune-theme();",
        "root.studio-save-override();",
        "root.studio-save-preset(",
        "root.studio-duplicate-preset(",
        "root.studio-rename-preset(",
        "root.studio-delete-preset();",
        "root.studio-export-preset();",
        "root.studio-import-preset();",
        "root.studio-token-committed(id, hex);",
        "root.studio-token-restore(id);",
        "root.studio-restore-group(root.studio-group);",
        "root.studio-recent-clicked(c.hex);",
        "@tr(\"Tune Theme\")",
        "@tr(\"Reset Theme\")",
        "@tr(\"Save Override\")",
        "@tr(\"Save as Preset\")",
        "@tr(\"Add Theme\")",
        "@tr(\"Tune Group\")",
        "@tr(\"Restore Group\")",
        "@tr(\"Restore\")",
    ] {
        assert!(
            src.contains(needle),
            "Theme Studio source missing {needle:?}"
        );
    }
}

#[test]
fn theme_studio_headless_suite() {
    init_platform();
    scenario_settings_entry_and_dedicated_page_navigation();
    scenario_gallery_cards_show_preview_and_four_zone_strip();
    scenario_editor_rows_opacity_group_live_preview_and_callbacks();
}
