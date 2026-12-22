//! Headless render checks for the rail app logo and the Home top-bar account avatar.
//!
//! The signed-in avatar moved from the left navigation rail (always the Aira logo, as in the
//! Kotlin AppNavigationRail) into the Home top bar, where it opens the existing account dialog.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use aira_ui::AppWindow;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Rgba8Pixel, SharedPixelBuffer};

fn snapshot(ui: &AppWindow) -> (u32, u32, Vec<Rgba8Pixel>) {
    let shot = ui.window().take_snapshot().expect("render snapshot");
    (shot.width(), shot.height(), shot.as_slice().to_vec())
}

fn solid_image(r: u8, g: u8, b: u8) -> slint::Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(8, 8);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    slint::Image::from_rgba8(buffer)
}

fn region(
    pixels: &[Rgba8Pixel],
    width: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> Vec<Rgba8Pixel> {
    let mut out = Vec::new();
    for y in y0..y1 {
        for x in x0..x1 {
            out.push(pixels[(y * width + x) as usize]);
        }
    }
    out
}

fn region_diff(a: &[Rgba8Pixel], b: &[Rgba8Pixel]) -> usize {
    a.iter()
        .zip(b.iter())
        .filter(|(p, q)| p.r != q.r || p.g != q.g || p.b != q.b || p.a != q.a)
        .count()
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(60));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
}

#[test]
fn rail_always_shows_logo_and_home_top_bar_avatar_opens_accounts() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");

    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("home".into());
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 820.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));

    let opened = Rc::new(Cell::new(0u32));
    {
        let opened = opened.clone();
        ui.on_account_dialog_open(move || opened.set(opened.get() + 1));
    }

    // Logged out: rail logo at the top-left (80 px rail, 16 px top padding, 48 px circle).
    ui.set_account_logged_in(false);
    ui.set_account_initials("".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let (w, h, out_px) = snapshot(&ui);
    assert_eq!((w, h), (1280, 820), "snapshot size must be stable");
    let rail_out = region(&out_px, w, 16, 16, 64, 64);
    let rail_surface = region(&out_px, w, 2, 2, 10, 10)
        .into_iter()
        .next()
        .expect("rail surface pixel");
    let rail_variant = region(&out_px, w, 18, 38, 22, 42)
        .into_iter()
        .next()
        .expect("rail circle pixel");
    let logo_pixels = rail_out
        .iter()
        .filter(|p| {
            !(p.r == rail_surface.r && p.g == rail_surface.g && p.b == rail_surface.b)
                && !(p.r == rail_variant.r && p.g == rail_variant.g && p.b == rail_variant.b)
        })
        .count();
    assert!(
        logo_pixels > 150,
        "rail top slot must render the Aira logo (non-background pixels={logo_pixels})"
    );

    // Logged-out Home top bar has no avatar: clicking that corner must not open accounts.
    click(&ui, w as f32 - 36.0, 32.0);
    assert_eq!(
        opened.get(),
        0,
        "logged-out top bar must not open account dialog"
    );
    assert!(
        !ui.get_show_account_dialog(),
        "logged-out account dialog stays closed"
    );
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(2.0, 2.0),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(160));

    // Logged in with initials: rail stays byte-identical (app logo only); avatar appears top-right.
    ui.set_account_logged_in(true);
    ui.set_account_name("Alice Smith".into());
    ui.set_account_initials("AS".into());
    ui.set_account_thumb(slint::Image::default());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let (w, _h, initials_px) = snapshot(&ui);
    let rail_initials = region(&initials_px, w, 16, 16, 64, 64);
    assert_eq!(
        rail_out, rail_initials,
        "left rail must show the same app logo when signed in (no account avatar/initials)"
    );
    let avatar_box = |px: &[Rgba8Pixel]| region(px, w, w - 58, 10, w - 14, 54);
    let signed_out_avatar = avatar_box(&out_px);
    let signed_in_initials = avatar_box(&initials_px);
    let initials_diff = region_diff(&signed_out_avatar, &signed_in_initials);
    assert!(
        initials_diff > 20,
        "Home top bar must show the signed-in initials avatar (differing={initials_diff})"
    );
    // The avatar only affects the Home top bar; rail and feed stay unchanged.
    let mut changed_body = 0usize;
    for y in 64..h {
        for x in 0..w {
            let a = out_px[(y * w + x) as usize];
            let b = initials_px[(y * w + x) as usize];
            if a.r != b.r || a.g != b.g || a.b != b.b || a.a != b.a {
                changed_body += 1;
            }
        }
    }
    assert_eq!(
        changed_body, 0,
        "account avatar move must only affect the Home top bar (rail/feed unchanged)"
    );

    // Real avatar image covers the initials fallback in the same circular slot.
    ui.set_account_thumb(solid_image(230, 40, 60));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let (w, _h, thumb_px) = snapshot(&ui);
    let center = thumb_px[(32 * w + (w - 36)) as usize];
    assert!(
        center.r > 200 && center.g < 70 && center.b < 80 && center.a == 255,
        "Home top-bar avatar must render the account image, got {:?}",
        (center.r, center.g, center.b, center.a)
    );
    let rail_thumb = region(&thumb_px, w, 16, 16, 64, 64);
    assert_eq!(
        rail_out, rail_thumb,
        "rail logo must not change when the account image changes"
    );

    // Clicking the Home top-bar avatar opens the existing account manager dialog.
    click(&ui, w as f32 - 36.0, 32.0);
    assert_eq!(
        opened.get(),
        1,
        "top-bar avatar must trigger account-dialog-open"
    );
    assert!(
        ui.get_show_account_dialog(),
        "top-bar avatar must open the account manager dialog"
    );

    // Fallback when logged in with neither image nor initials still renders a person icon.
    ui.set_show_account_dialog(false);
    ui.set_account_thumb(slint::Image::default());
    ui.set_account_initials("".into());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let (_w, _h, fallback_px) = snapshot(&ui);
    let fallback_diff = region_diff(&avatar_box(&out_px), &avatar_box(&fallback_px));
    assert!(
        fallback_diff > 15,
        "empty initials/image avatar must show the person fallback icon (differing={fallback_diff})"
    );
}
