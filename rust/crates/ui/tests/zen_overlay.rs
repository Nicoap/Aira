//! Headless interaction/render checks for the Zen fullscreen player.
//!
//! Uses Slint's testing backend with the Skia software rasterizer so snapshots have real RGBA
//! pixels (including alpha). Run with `cargo test -p aira-ui --offline`.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use aira_ui::AppWindow;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, VecModel};

fn send_click(ui: &AppWindow, x: f32, y: f32, button: PointerEventButton) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
}

#[test]
fn zen_overlay_is_opaque_full_window_blocks_clicks_and_auto_hides() {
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
    ui.set_theme_background(slint::Color::from_rgb_u8(19, 24, 31));
    // Reproduce the desktop-leak setup: custom photo background makes the normal window clear
    // transparent and pages render transparent over it.
    ui.set_background_image_enabled(true);
    ui.set_now_title("Zen Title".into());
    ui.set_now_subtitle("Artist A".into());
    ui.set_now_artist("Artist A".into());
    ui.set_now_track_id("track-1".into());
    ui.set_quick_items(ModelRc::new(VecModel::from(vec![aira_ui::CardItem {
        id: "quick-1".into(),
        title: "Underlying card".into(),
        subtitle: "Artist A".into(),
        artists: "Artist A".into(),
        cover: slint::Image::default(),
        is_round: false,
        liked: false,
        disliked: false,
    }])));
    ui.show().expect("show window");

    let played_quick = Rc::new(Cell::new(false));
    {
        let played_quick = played_quick.clone();
        ui.on_play_quick(move |_| played_quick.set(true));
    }
    let backward_seeks = Rc::new(Cell::new(0u32));
    {
        let backward_seeks = backward_seeks.clone();
        ui.on_seek_backward_5(move || backward_seeks.set(backward_seeks.get() + 1));
    }
    let exited = Rc::new(Cell::new(false));
    {
        let exited = exited.clone();
        let weak = ui.as_weak();
        ui.on_exit_fullscreen(move || {
            exited.set(true);
            if let Some(ui) = weak.upgrade() {
                ui.set_app_fullscreen(false);
            }
        });
    }

    ui.set_app_fullscreen(true);
    // Flush queued property change handlers (app-fullscreen starts the 3 s auto-hide timer).
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert!(
        ui.get_zen_controls_visible(),
        "controls start visible in Zen"
    );

    // The full window must be opaque (alpha 255 everywhere) and the corners match the theme: no
    // desktop alpha, no ghosted Home/settings shell under the Zen backdrop.
    let shot = ui.window().take_snapshot().expect("render Zen snapshot");
    let width = shot.width();
    let height = shot.height();
    assert!(width > 0 && height > 0);
    let bytes = shot.as_slice();
    let transparent = bytes.iter().filter(|px| px.a != 255).count();
    assert_eq!(transparent, 0, "Zen frame must be fully opaque");
    for (x, y) in [
        (0u32, 0u32),
        (width - 1, 0),
        (0, height - 1),
        (width - 1, height - 1),
    ] {
        let px = bytes[(y * width + x) as usize];
        assert_eq!(
            (px.r, px.g, px.b, px.a),
            (19, 24, 31, 255),
            "corner ({x},{y}) must be the opaque theme backdrop"
        );
    }

    // Auto-hide after 3 s (old FullscreenPlayer 3000 ms), tap shows controls again without
    // activating the Home card underneath (click-through), second tap hides again.
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(3100));
    assert!(
        !ui.get_zen_controls_visible(),
        "Zen controls auto-hide after 3 s"
    );

    send_click(&ui, 100.0, 300.0, PointerEventButton::Left);
    assert!(
        ui.get_zen_controls_visible(),
        "tap on Zen shows hidden controls"
    );
    assert!(
        !played_quick.get(),
        "Zen click must not leak to the card underneath"
    );

    // Wait past the double-tap window before the second single tap.
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(700));
    send_click(&ui, 100.0, 300.0, PointerEventButton::Left);
    assert!(
        !ui.get_zen_controls_visible(),
        "tap again hides Zen controls"
    );
    assert!(!played_quick.get());

    // A quick double-tap seeks backward 5 s (old FullscreenPlayer gesture); it still must not
    // trigger the Home card hidden underneath Zen.
    send_click(&ui, 100.0, 300.0, PointerEventButton::Left);
    send_click(&ui, 100.0, 300.0, PointerEventButton::Left);
    assert_eq!(
        backward_seeks.get(),
        1,
        "double-tap on the left Zen half must seek backward 5 s"
    );
    assert!(!played_quick.get());

    // Nested lyrics should return to Zen before Escape exits the window.
    let weak = ui.as_weak();
    ui.on_close_fullscreen_lyrics(move || weak.unwrap().set_show_fullscreen_lyrics(false));
    ui.set_show_fullscreen_lyrics(true);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(32));
    assert!(!ui.get_show_fullscreen_lyrics());
    assert!(ui.get_app_fullscreen() && !exited.get());
    assert!(ui.get_zen_controls_visible());
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(3100));
    assert!(!ui.get_zen_controls_visible());

    // Esc exits Zen even while controls are hidden.
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));
    assert!(exited.get(), "Esc must invoke exit-fullscreen");
    assert!(!ui.get_app_fullscreen());
}
