//! Headless editing/clipboard shortcut checks for every app text field.
//!
//! Slint's native `TextInput` shortcuts only match Latin key text, so on RU/UA/BY layouts
//! Ctrl+V/C/X/A/Z/Y arrive as Cyrillic `event.text`. `EditTextInput` maps those layout letters
//! onto the native edit operations. Uses the testing backend's in-memory clipboard.

use std::time::Duration;

use aira_ui::AppWindow;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition};

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
}

fn press(ui: &AppWindow, text: impl Into<slint::SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.into() });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
}

fn release(ui: &AppWindow, text: impl Into<slint::SharedString>) {
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: text.into() });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(5));
}

fn typ(ui: &AppWindow, text: &str) {
    for ch in text.chars() {
        press(ui, ch.to_string());
    }
}

fn chord(ui: &AppWindow, key_text: &str) {
    let ctrl = char::from(Key::Control).to_string();
    press(ui, ctrl.clone());
    press(ui, key_text);
    release(ui, key_text);
    release(ui, ctrl);
}

fn named(ui: &AppWindow, key: Key) {
    press(ui, char::from(key).to_string());
}

#[test]
fn text_inputs_support_clipboard_and_editing_on_latin_and_cyrillic_layouts() {
    let backend = i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: true,
            threading: true,
            renderer_name: None,
        },
    );
    slint::platform::set_platform(Box::new(backend)).expect("install testing platform");

    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("search".into());
    ui.show().expect("show window");
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(0));

    // Focus the search field by clicking it, then verify normal typing is untouched.
    click(&ui, 300.0, 32.0);
    typ(&ui, "abc");
    assert_eq!(ui.get_search_text(), "abc");

    // Backspace/Delete and cursor movement still work natively through the wrapper.
    named(&ui, Key::Backspace);
    assert_eq!(ui.get_search_text(), "ab");
    named(&ui, Key::Home);
    named(&ui, Key::Delete);
    assert_eq!(ui.get_search_text(), "b");
    typ(&ui, "x");
    named(&ui, Key::End);
    typ(&ui, "yz");
    assert_eq!(ui.get_search_text(), "xbyz");

    // RU layout Ctrl+A (Ф) selects all; Backspace clears the selection.
    chord(&ui, "ф");
    named(&ui, Key::Backspace);
    assert_eq!(ui.get_search_text(), "");

    // Seed the clipboard via RU Ctrl+C (С): type, select all, copy.
    typ(&ui, "alpha beta");
    chord(&ui, "ф");
    chord(&ui, "с");
    // RU Ctrl+X (Ч) cuts the whole selection.
    chord(&ui, "ч");
    assert_eq!(ui.get_search_text(), "");
    // RU Ctrl+V (М) pastes exactly once at the cursor.
    chord(&ui, "м");
    assert_eq!(ui.get_search_text(), "alpha beta");
    // Pasting over a full selection replaces it (no doubled clipboard text).
    chord(&ui, "ф");
    chord(&ui, "м");
    assert_eq!(ui.get_search_text(), "alpha beta");

    // RU Ctrl+Z (Я) undoes the paste, RU Ctrl+Y (Н) redoes it.
    chord(&ui, "я");
    assert_eq!(ui.get_search_text(), "");
    chord(&ui, "н");
    assert_eq!(ui.get_search_text(), "alpha beta");

    // Latin layout remains correct and accepts only one paste (no native double handling).
    chord(&ui, "a");
    typ(&ui, "XYZ");
    assert_eq!(ui.get_search_text(), "XYZ");
    chord(&ui, "a");
    chord(&ui, "c");
    chord(&ui, "x");
    assert_eq!(ui.get_search_text(), "");
    chord(&ui, "v");
    assert_eq!(ui.get_search_text(), "XYZ");
    chord(&ui, "z");
    assert_eq!(ui.get_search_text(), "");
    chord(&ui, "y");
    assert_eq!(ui.get_search_text(), "XYZ");

    // Ctrl+Shift+Z redo works with both Latin and Cyrillic letters (Z / Я).
    chord(&ui, "z");
    assert_eq!(ui.get_search_text(), "");
    let ctrl = char::from(Key::Control).to_string();
    let shift = char::from(Key::Shift).to_string();
    press(&ui, ctrl.clone());
    press(&ui, shift.clone());
    press(&ui, "я");
    release(&ui, "я");
    release(&ui, shift);
    release(&ui, ctrl);
    assert_eq!(ui.get_search_text(), "XYZ");

    // Every editable field must use the shared wrapper rather than bare TextInput.
    let src = include_str!("../ui/app.slint");
    assert!(src.contains("component EditTextInput inherits TextInput"));
    assert!(
        !src.lines()
            .any(|line| line.trim_start().starts_with("TextInput ")),
        "all editable fields must use EditTextInput"
    );
    assert!(
        src.matches("EditTextInput {").count() >= 6,
        "search, scrobbling, sleep, login and dialog fields use EditTextInput"
    );
}
