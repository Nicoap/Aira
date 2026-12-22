//! Headless check for the bottom MiniPlayerBar after a failed stream resolve:
//! the bar stays visible with the track metadata and its play/pause control still
//! fires the host toggle callback (which retries resolution).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Mutex, Once};
use std::time::Duration;

use aira_ui::AppWindow;
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Rgba8Pixel};

static INIT: Once = Once::new();
static SERIAL: Mutex<()> = Mutex::new(());

fn init_platform() {
    INIT.call_once(|| {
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

fn tick(ms: u64) {
    let mut passed = 0u64;
    while passed < ms {
        let step = (ms - passed).min(16);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(step));
        passed += step;
    }
}

struct Shot {
    w: u32,
    h: u32,
    px: Vec<Rgba8Pixel>,
}

fn snapshot(ui: &AppWindow) -> Shot {
    let shot = ui.window().take_snapshot().expect("snapshot");
    Shot {
        w: shot.width(),
        h: shot.height(),
        px: shot.as_slice().to_vec(),
    }
}

fn accent_at(shot: &Shot, x: i32, y: i32, accent: (u8, u8, u8)) -> bool {
    if x < 0 || y < 0 || x >= shot.w as i32 || y >= shot.h as i32 {
        return false;
    }
    let p = shot.px[(y as u32 * shot.w + x as u32) as usize];
    (p.r as i32 - accent.0 as i32).abs() <= 28
        && (p.g as i32 - accent.1 as i32).abs() <= 28
        && (p.b as i32 - accent.2 as i32).abs() <= 28
        && p.a >= 200
}

fn bbox_accent(
    shot: &Shot,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    accent: (u8, u8, u8),
) -> Option<(i32, i32, i32, i32)> {
    let mut bb: Option<(i32, i32, i32, i32)> = None;
    for y in y0.max(0)..y1.min(shot.h as i32) {
        for x in x0.max(0)..x1.min(shot.w as i32) {
            if accent_at(shot, x, y, accent) {
                bb = Some(match bb {
                    None => (x, y, x, y),
                    Some((ax, ay, bx, by)) => (ax.min(x), ay.min(y), bx.max(x), by.max(y)),
                });
            }
        }
    }
    bb
}

fn build_ui() -> AppWindow {
    let ui = AppWindow::new().expect("create AppWindow");
    ui.window().set_size(LogicalSize::new(1280.0, 780.0));
    ui.set_active_page("home".into());
    ui.set_is_loading(false);
    ui.set_home_refreshing(false);
    ui.set_quick_title("Listen again".into());
    ui.set_quick_items(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::<
        aira_ui::CardItem,
    >::from(
        Vec::new()
    ))));
    ui.set_home_rows(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::<
        aira_ui::HomeRowItem,
    >::from(
        Vec::new()
    ))));
    ui.set_home_shortcuts(slint::ModelRc::from(std::rc::Rc::new(slint::VecModel::<
        aira_ui::GenreChip,
    >::from(
        Vec::new()
    ))));
    // State after a stream resolution failure: metadata retained, stopped, not loading.
    ui.set_now_title("Failed Track".into());
    ui.set_now_subtitle("Artist".into());
    ui.set_now_artist("Artist".into());
    ui.set_now_track_id("track:failed-1".into());
    ui.set_now_visible(false);
    ui.set_now_maximized(false);
    ui.set_is_playing(false);
    ui.set_status_text("Не удалось получить поток".into());
    ui.show().expect("show window");
    tick(340);
    ui
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    tick(32);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    tick(48);
}

#[test]
fn mini_player_stays_visible_after_failure_and_toggle_requests_retry() {
    let _guard = SERIAL.lock().unwrap();
    init_platform();
    let clicks = Rc::new(Cell::new(0u32));
    let ui = build_ui();
    {
        let c = clicks.clone();
        ui.on_toggle_play(move || c.set(c.get() + 1));
    }

    let shot = snapshot(&ui);
    let bar_y = 780 - 84;
    // The mini-player bar background (#06050F in Graphite) must be rendered in the bottom
    // strip instead of the page background (#0F0E27).
    let bar_bg = shot.px[((bar_y + 10) as u32 * shot.w + 500) as usize];
    assert!(
        bar_bg.r < 20 && bar_bg.g < 20 && bar_bg.b < 30 && bar_bg.a >= 250,
        "bottom mini-player bar must remain visible after a resolve failure, got {bar_bg:?}"
    );

    // Its accent play control is still drawn and clickable.
    let accent = (0xFD, 0xC5, 0xE2);
    let (x0, y0, x1, y1) = bbox_accent(&shot, 600, bar_y, 680, 780, accent)
        .expect("mini-player play control must be visible after failure");
    let cx = (x0 + x1) / 2;
    let cy = (y0 + y1) / 2;
    click(&ui, cx as f32, cy as f32);
    assert_eq!(
        clicks.get(),
        1,
        "pressing play/pause after the error must invoke the host toggle/retry callback once"
    );

    // Rapid double-click is still delivered to the host state machine, which deduplicates
    // while resolving; the bar remains present during the retry loading state too.
    ui.set_is_loading(true);
    tick(80);
    let loading_shot = snapshot(&ui);
    assert!(
        bbox_accent(&loading_shot, 600, bar_y, 680, 780, accent).is_some(),
        "mini-player play/pause affordance must stay visible while retrying"
    );
    // Repeated failure returns to the same visible stopped bar state.
    ui.set_is_loading(false);
    ui.set_is_playing(false);
    ui.set_status_text("Не удалось получить поток".into());
    tick(80);
    let failed_again = snapshot(&ui);
    assert!(
        bbox_accent(&failed_again, 600, bar_y, 680, 780, accent).is_some(),
        "repeat failure must keep the mini-player retry control visible"
    );
}
