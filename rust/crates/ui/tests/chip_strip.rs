//! Headless interaction checks for horizontal chip strips.
//! Uses Slint's testing backend with the Skia software rasterizer.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use aira_ui::{AppWindow, GenreChip};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel};

fn snapshot(ui: &AppWindow) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
    ui.window().take_snapshot().expect("render snapshot")
}

#[test]
fn home_chip_row_scrolls_with_vertical_wheel_and_keeps_chips_clickable() {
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
    let chips: Vec<GenreChip> = (0..36)
        .map(|i| GenreChip {
            id: format!("genre-{i}").into(),
            name: format!("Long filter chip label {i}").into(),
        })
        .collect();
    ui.set_home_chips(ModelRc::new(VecModel::from(chips)));
    ui.show().expect("show window");
    ui.window().set_size(LogicalSize::new(1280.0, 800.0));
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(400));

    let selected = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let selected = selected.clone();
        ui.on_home_genre_selected(move |id| selected.borrow_mut().push(id.to_string()));
    }

    let click = |x: f32, y: f32| {
        let pos = LogicalPosition::new(x, y);
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position: pos });
        ui.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button: PointerEventButton::Left,
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(180));
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(180));
    };

    // The first chip starts after the 80 px rail + 15 px strip inset and is clickable.
    click(130.0, 86.0);
    assert!(
        selected.borrow().iter().any(|id| id == "genre-0"),
        "first home chip should be clickable before scrolling: {:?}",
        selected.borrow()
    );

    let before = snapshot(&ui);
    // Right arrow affordance is visible while the row overflows and advances the strip.
    click(1220.0, 87.0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let after_next = snapshot(&ui);
    assert_ne!(
        before.as_slice(),
        after_next.as_slice(),
        "right arrow should scroll overflowing chip row forward"
    );
    // Return to the start with the left arrow before wheel assertions.
    click(80.0 + 15.0, 87.0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let before = snapshot(&ui);
    let row_pos = LogicalPosition::new(360.0, 86.0);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: row_pos });
    // A normal vertical mouse-wheel notch must scroll the horizontal chip row.
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: row_pos,
        delta_x: 0.0,
        delta_y: -160.0,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    let after_wheel = snapshot(&ui);
    assert_ne!(
        before.as_slice(),
        after_wheel.as_slice(),
        "vertical wheel over home chips should pan the row horizontally"
    );

    // Horizontal trackpad delta works as well.
    ui.window().dispatch_event(WindowEvent::PointerScrolled {
        position: row_pos,
        delta_x: -120.0,
        delta_y: 0.0,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(80));
    let after_hwheel = snapshot(&ui);
    assert_ne!(
        after_wheel.as_slice(),
        after_hwheel.as_slice(),
        "horizontal wheel delta should pan the chip row"
    );

    // Chips under the pointer remain clickable after scrolling (wheel catcher must not eat clicks).
    selected.borrow_mut().clear();
    click(360.0, 86.0);
    assert!(
        selected
            .borrow()
            .first()
            .map(|id| id.starts_with("genre-") && id != "genre-0")
            .unwrap_or(false),
        "scrolled chip should be clickable and select a later chip: {:?}",
        selected.borrow()
    );

    // Left arrow affordance appears once scrolled and clicking it scrolls back toward the start.
    let before_prev = snapshot(&ui);
    click(80.0 + 15.0, 87.0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(120));
    let after_prev = snapshot(&ui);
    assert_ne!(
        before_prev.as_slice(),
        after_prev.as_slice(),
        "left arrow should scroll the chip row back"
    );
}
