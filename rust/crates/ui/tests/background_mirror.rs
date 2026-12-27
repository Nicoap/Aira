//! Headless checks for the custom background mirror toggles in Settings (background section).
//!
//! Uses Slint's testing backend with the Skia software rasterizer:
//! `cargo test -p aira-ui --offline --test background_mirror`.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use aira_ui::AppWindow;
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Image, LogicalPosition, LogicalSize, Rgba8Pixel, SharedPixelBuffer};

fn advance(ms: u64) {
    let steps = (ms / 16).max(1);
    for _ in 0..steps {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis((ms / steps).max(1)));
    }
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
}

fn dump_ppm(shot: &SharedPixelBuffer<Rgba8Pixel>, name: &str) {
    let Ok(dir) = std::env::var("AIRA_BG_MIRROR_SNAPSHOT_DIR") else {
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

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(16);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    advance(32);
}

/// Find the settings label text (English source or bundled Russian catalog, depending on the
/// test host locale).
fn find_label(ui: &AppWindow, labels: &[&str]) -> Option<i_slint_backend_testing::ElementHandle> {
    let labels: Vec<String> = labels.iter().map(|s| s.to_string()).collect();
    ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(move |h| {
            h.accessible_label()
                .map(|l| labels.iter().any(|want| l.as_str() == want))
                .unwrap_or(false)
        })
        .find_first()
}

/// Click the row switch (the row TouchArea spans the full row, so clicking the label center
/// toggles it).
fn toggle_row(ui: &AppWindow, labels: &[&str]) -> (f32, f32) {
    let handle = find_label(ui, labels)
        .unwrap_or_else(|| panic!("settings row label {:?} not found", labels.first()));
    let pos = handle.absolute_position();
    let size = handle.size();
    let center = (pos.x + size.width / 2.0, pos.y + size.height / 2.0);
    click(ui, center.0, center.1);
    center
}

/// 16x16 checker of left half red (255,0,0) and right half blue (0,0,255).
fn halves_image(swap: bool) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for (i, px) in buffer.make_mut_slice().iter_mut().enumerate() {
        let x = i % 16;
        let left = x < 8;
        let red_side = if swap { !left } else { left };
        *px = if red_side {
            Rgba8Pixel {
                r: 255,
                g: 0,
                b: 0,
                a: 255,
            }
        } else {
            Rgba8Pixel {
                r: 0,
                g: 0,
                b: 255,
                a: 255,
            }
        };
    }
    Image::from_rgba8(buffer)
}

#[test]
fn settings_background_mirror_switches_emit_and_update_preview() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");

    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 1200.0));
    ui.set_active_page("settings".into());
    // Wallpaper controls now live on the dedicated Theme Studio page (Settings > Theme > Wallpaper).
    ui.set_settings_page("theme".into());
    ui.set_studio_tab("wallpaper".into());
    ui.set_background_image_enabled(true);
    ui.set_background_image_path("C:/pics/wall.png".into());
    ui.set_background_image_aspect(1.0);
    ui.set_background_fit("cover".into());
    ui.set_background_mirror_x(false);
    ui.set_background_mirror_y(false);
    ui.set_background_image(halves_image(false));
    ui.show().expect("show window");
    advance(300);

    let changes = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    {
        let changes = changes.clone();
        ui.on_setting_changed(move |section, value| {
            changes
                .borrow_mut()
                .push((section.to_string(), value.to_string()));
        });
    }

    // Both switches start off and are independent. Locate the rows first (English source or RU).
    const MIRROR_X: &[&str] = &["Mirror horizontally", "Отразить по горизонтали"];
    const MIRROR_Y: &[&str] = &["Mirror vertically", "Отразить по вертикали"];
    assert!(!ui.get_background_mirror_x());
    assert!(!ui.get_background_mirror_y());
    assert!(
        find_label(&ui, MIRROR_X).is_some(),
        "Mirror horizontally label must exist"
    );
    // The position editor canvas is located through its accessible label (the wallpaper tab
    // also hosts the library strip, toolbar and sliders above/below it). The 1:1 sample photo is
    // centered in the cover-fitted canvas, so scan the centered square inside the canvas.
    let preview = wallpaper_preview(&ui);
    let preview_pos = preview.absolute_position();
    let preview_size = preview.size();
    let side = preview_size.height.min(preview_size.width);
    let center_x = preview_pos.x + preview_size.width / 2.0;
    let center_y = preview_pos.y + preview_size.height / 2.0;
    let preview_x0 = (center_x - side / 2.0 + 6.0).max(0.0) as u32;
    let preview_x1 = (center_x + side / 2.0 - 6.0).max(0.0) as u32;
    let preview_top = (center_y - side / 2.0 + 6.0).max(0.0) as u32;
    let preview_bottom = (center_y + side / 2.0 - 6.0).max(0.0) as u32;

    // Preview shows the left-red / right-blue photo before mirroring (the full-window backdrop
    // also renders the same image behind the settings page, so only scan the preview box).
    let shot = ui.window().take_snapshot().expect("snapshot");
    dump_ppm(&shot, "settings-mirror-off.ppm");
    let (red_mean, blue_mean, red_n, blue_n) =
        scan_preview(&shot, preview_x0, preview_x1, preview_top, preview_bottom);
    assert!(
        red_n > 50 && blue_n > 50,
        "background preview should render the red/blue sample photo (red={red_n}, blue={blue_n})"
    );
    assert!(
        red_mean < blue_mean,
        "unmirrored preview should show red left of blue (red mean x={red_mean}, blue mean x={blue_mean})"
    );

    // Horizontal switch toggles on, reports setting-changed, and leaves vertical untouched.
    toggle_row(&ui, MIRROR_X);
    assert!(
        ui.get_background_mirror_x(),
        "clicking Mirror horizontally should turn the bound switch on"
    );
    assert!(!ui.get_background_mirror_y());
    assert!(
        changes
            .borrow()
            .iter()
            .any(|(s, v)| s == "background-mirror-x" && v == "true"),
        "Mirror horizontally should emit setting-changed(background-mirror-x,true), got {:?}",
        changes.borrow()
    );

    // Vertical switch independently toggles on.
    toggle_row(&ui, MIRROR_Y);
    assert!(ui.get_background_mirror_x());
    assert!(ui.get_background_mirror_y());
    assert!(
        changes
            .borrow()
            .iter()
            .any(|(s, v)| s == "background-mirror-y" && v == "true"),
        "Mirror vertically should emit setting-changed(background-mirror-y,true), got {:?}",
        changes.borrow()
    );

    // Host pushes the mirrored frame buffer into the same property the preview consumes; preview
    // then shows blue left of red (live update without touching other controls). Capture the
    // snapshot while both switches are on.
    ui.set_background_image(halves_image(true));
    advance(260);
    let shot2 = ui.window().take_snapshot().expect("snapshot mirrored");
    dump_ppm(&shot2, "settings-mirror-on.ppm");
    let (red_mean2, blue_mean2, red_n2, blue_n2) =
        scan_preview(&shot2, preview_x0, preview_x1, preview_top, preview_bottom);
    assert!(
        red_n2 > 50 && blue_n2 > 50 && blue_mean2 < red_mean2,
        "mirrored preview frame should show blue left of red (red={red_n2} blue={blue_n2} red mean x={red_mean2}, blue mean x={blue_mean2})"
    );

    // Turning horizontal back off keeps vertical on.
    toggle_row(&ui, MIRROR_X);
    assert!(!ui.get_background_mirror_x());
    assert!(ui.get_background_mirror_y());
    assert!(changes
        .borrow()
        .iter()
        .any(|(s, v)| s == "background-mirror-x" && v == "false"));

    // The draggable position preview mirrors the app window shape (1280x780) instead of the
    // wallpaper's own aspect, and keeps its height when the window is resized.
    let window_aspect = 1280.0 / 780.0;
    ui.set_background_image_aspect(0.5);
    advance(120);
    let before = wallpaper_preview(&ui).size();
    assert!(
        (before.width / before.height - window_aspect).abs() < 0.05,
        "preview should keep the app window aspect ({window_aspect:.3}) even for a 0.5 wallpaper, got {}x{}",
        before.width,
        before.height
    );
    assert!(
        (before.height - 236.0).abs() <= 1.0,
        "preview should fill the 236px editor slot, got {}x{}",
        before.width,
        before.height
    );
    ui.window().set_size(LogicalSize::new(1500.0, 900.0));
    advance(300);
    let after = wallpaper_preview(&ui).size();
    assert!(
        (after.width / after.height - window_aspect).abs() < 0.05,
        "resized preview should keep the app window aspect, got {}x{}",
        after.width,
        after.height
    );
    assert!(
        (after.width - before.width).abs() <= 1.0 && (after.height - before.height).abs() <= 1.0,
        "resize must not stretch the preview (before {}x{}, after {}x{})",
        before.width,
        before.height,
        after.width,
        after.height
    );

    // Uncovered areas and transparent pixels must reveal the theme background, not black.
    ui.set_theme_background(slint::Color::from_rgb_u8(255, 0, 255));
    ui.set_background_fit("contain".into());
    ui.set_background_image_opacity(1.0);
    ui.set_background_image_aspect(1.0);
    advance(160);
    let shot3 = ui.window().take_snapshot().expect("snapshot contain");
    dump_ppm(&shot3, "settings-contain.ppm");
    let px = shot3.as_slice()[(600 * shot3.width() + (shot3.width() - 8)) as usize];
    assert_eq!(
        (px.r, px.g, px.b),
        (255, 0, 255),
        "uncovered area of a contain-fitted wallpaper must show the theme background"
    );

    // The mirror rows are only shown while a custom background is present.
    ui.set_background_image_enabled(false);
    advance(120);
    assert!(
        find_label(&ui, MIRROR_X).is_none(),
        "mirror switches hide together with the rest of the background section"
    );
}

fn wallpaper_preview(ui: &AppWindow) -> i_slint_backend_testing::ElementHandle {
    ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::Button)
        .match_predicate(|h| {
            h.accessible_label()
                .map(|l| {
                    l.starts_with("Wallpaper position preview")
                        || l.starts_with("Превью положения обоев")
                })
                .unwrap_or(false)
        })
        .find_first()
        .expect("wallpaper position preview canvas exists")
}

fn scan_preview(
    shot: &SharedPixelBuffer<Rgba8Pixel>,
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
) -> (f32, f32, usize, usize) {
    let w = shot.width();
    let h = shot.height();
    let (mut rs, mut bs) = (0f32, 0f32);
    let (mut rn, mut bn) = (0usize, 0usize);
    for y in y0.min(h)..y1.min(h) {
        for x in x0.min(w)..x1.min(w) {
            let px = &shot.as_slice()[(y * w + x) as usize];
            if px.r as i32 > 100 && px.r as i32 > px.b as i32 + 40 && px.g < 80 {
                rs += x as f32;
                rn += 1;
            }
            if px.b as i32 > 100 && px.b as i32 > px.r as i32 + 40 && px.g < 80 {
                bs += x as f32;
                bn += 1;
            }
        }
    }
    (rs / rn.max(1) as f32, bs / bn.max(1) as f32, rn, bn)
}
