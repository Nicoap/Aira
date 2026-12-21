//! Headless render checks for the account avatar fallback in the navigation rail.

use std::time::Duration;

use aira_ui::AppWindow;
use slint::ComponentHandle;

fn render_with_avatar_state(initials: &str, image: slint::Image) -> (u32, Vec<slint::Rgba8Pixel>) {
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
    ui.set_account_logged_in(true);
    ui.set_account_name("Alice Smith".into());
    ui.set_account_initials(initials.into());
    ui.set_account_thumb(image);
    ui.show().expect("show window");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let shot = ui.window().take_snapshot().expect("render snapshot");
    (shot.width(), shot.as_slice().to_vec())
}

fn rail_avatar_pixels(pixels: &[slint::Rgba8Pixel], width: u32) -> Vec<slint::Rgba8Pixel> {
    let mut out = Vec::new();
    for y in 16..64u32 {
        for x in 16..64u32 {
            out.push(pixels[(y * width + x) as usize]);
        }
    }
    out
}

#[test]
fn account_avatar_renders_initials_and_image_without_network() {
    // The testing backend is process-global; render one window at a time in a single test.
    let (width, empty) = render_with_avatar_state("", slint::Image::default());
    let without_initials = rail_avatar_pixels(&empty, width);
    drop(empty);

    // A second AppWindow in the same process needs the already-installed backend.
    let ui = AppWindow::new().expect("create second AppWindow");
    ui.set_active_page("home".into());
    ui.set_account_logged_in(true);
    ui.set_account_name("Alice Smith".into());
    ui.set_account_initials("AS".into());
    ui.show().expect("show second window");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let shot = ui
        .window()
        .take_snapshot()
        .expect("render initials snapshot");
    assert_eq!(shot.width(), width, "snapshot width should be stable");
    let with_initials = rail_avatar_pixels(shot.as_slice(), width);
    let differing = without_initials
        .iter()
        .zip(with_initials.iter())
        .filter(|(a, b)| a.r != b.r || a.g != b.g || a.b != b.b || a.a != b.a)
        .count();
    assert!(
        differing > 20,
        "initials fallback must render visible glyph pixels in the rail avatar (differing={differing})"
    );

    // A real image must cover the initials fallback in the same circular slot.
    let red = slint::Image::from_rgba8(
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            &[
                255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
            ],
            2,
            2,
        ),
    );
    ui.set_account_thumb(red);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    let shot = ui.window().take_snapshot().expect("render image snapshot");
    let center = shot.as_slice()[(40 * width + 40) as usize];
    assert!(
        center.r > 200 && center.g < 50 && center.b < 50 && center.a == 255,
        "account image must be rendered in the rail avatar circle, got {:?}",
        (center.r, center.g, center.b, center.a)
    );
}
