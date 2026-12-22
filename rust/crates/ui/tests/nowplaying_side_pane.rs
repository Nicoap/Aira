//! Headless render + interaction checks for the maximized Now Playing side-pane toggle:
//! collapse the right Lyrics/Queue/Description pane, let the player take the full window width
//! (40 px symmetric gutters), then expand and restore the selected tab. Also covers the
//! accessible label and Space keyboard activation.
//!
//! Run with: `cargo test -p aira-ui --offline --test nowplaying_side_pane`

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use aira_ui::{AppWindow, CardItem};
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, LogicalSize, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    VecModel,
};

const W: f32 = 1300.0;
const H: f32 = 818.0;
const SURFACE: (u8, u8, u8) = (0x06, 0x05, 0x0F);
const COVER: (u8, u8, u8) = (0x00, 0xD2, 0xFF);

static PLATFORM: Once = Once::new();

fn solid_image(r: u8, g: u8, b: u8) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
    for px in buffer.make_mut_slice() {
        *px = Rgba8Pixel { r, g, b, a: 255 };
    }
    Image::from_rgba8(buffer)
}

fn queue() -> Vec<CardItem> {
    (0..8)
        .map(|i| CardItem {
            id: format!("q-{i}").into(),
            title: format!("Long queue track title {i} that must stay inside the right SidePane")
                .into(),
            subtitle: "Long artist name, second artist, third artist".into(),
            artists: "Long Artist Name".into(),
            cover: solid_image(220, 180, 40),
            is_round: false,
            liked: i == 0,
            disliked: false,
        })
        .collect()
}

fn settle() {
    for _ in 0..18 {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    }
}

struct Shot {
    w: u32,
    h: u32,
    px: Vec<Rgba8Pixel>,
}

fn snapshot(ui: &AppWindow) -> Shot {
    let snap = ui.window().take_snapshot().expect("render snapshot");
    Shot {
        w: snap.width(),
        h: snap.height(),
        px: snap.as_slice().to_vec(),
    }
}

fn bounds(
    shot: &Shot,
    rgb: (u8, u8, u8),
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
) -> Option<(u32, u32, u32, u32)> {
    let mut out: Option<(u32, u32, u32, u32)> = None;
    for y in y0..y1.min(shot.h) {
        for x in x0..x1.min(shot.w) {
            let p = shot.px[(y * shot.w + x) as usize];
            if p.a == 255 && (p.r, p.g, p.b) == rgb {
                out = Some(match out {
                    None => (x, x, y, y),
                    Some((ax, bx, ay, by)) => (ax.min(x), bx.max(x), ay.min(y), by.max(y)),
                });
            }
        }
    }
    out
}

fn click(ui: &AppWindow, x: f32, y: f32) {
    let pos = LogicalPosition::new(x, y);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(15));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(15));
}

fn button_labels(ui: &AppWindow) -> Vec<String> {
    ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::Button)
        .find_all()
        .iter()
        .filter_map(|h| h.accessible_label().map(|l| l.to_string()))
        .collect()
}

fn has_label(ui: &AppWindow, labels: &[&str]) -> bool {
    let actual = button_labels(ui);
    labels
        .iter()
        .any(|wanted| actual.iter().any(|l| l == wanted))
}

/// Centre of the visible labeled pill (not the compact 38 px header icon): both controls carry
/// the same accessible action label, and the pill is the wide one that sits on the pane itself.
fn wide_button_center(ui: &AppWindow, labels: &[&str]) -> Option<(f32, f32)> {
    let handles = ElementQuery::from_root(ui)
        .match_accessible_role(AccessibleRole::Button)
        .find_all();
    for h in handles {
        let Some(label) = h.accessible_label() else {
            continue;
        };
        if !labels.iter().any(|wanted| *wanted == label.as_str()) {
            continue;
        }
        let size = h.size();
        if size.width > 70.0 {
            let pos = h.absolute_position();
            return Some((
                pos.x as f32 + size.width as f32 / 2.0,
                pos.y as f32 + size.height as f32 / 2.0,
            ));
        }
    }
    None
}

#[test]
fn nowplaying_side_pane_collapse_expand_and_keyboard() {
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

    let ui = AppWindow::new().expect("create AppWindow");
    ui.set_active_page("search".into());
    ui.set_now_visible(true);
    ui.set_now_maximized(true);
    ui.set_now_track_id("track-side-pane".into());
    ui.set_now_title("Midnight City".into());
    ui.set_now_subtitle("M83".into());
    ui.set_now_artist("M83".into());
    ui.set_now_album("Hurry Up, We're Dreaming".into());
    ui.set_now_cover(solid_image(COVER.0, COVER.1, COVER.2));
    ui.set_np_tab("queue".into());
    ui.set_queue_items(ModelRc::new(VecModel::from(queue())));
    ui.set_is_playing(true);
    ui.set_position(0.42);
    ui.set_position_text("1:43".into());
    ui.set_duration_text("4:03".into());
    ui.set_volume(0.48);

    let np_wave_width = Rc::new(RefCell::new(0.0f32));
    {
        let w = np_wave_width.clone();
        ui.on_wave_metrics(move |id, width, _height| {
            if id == "np" {
                *w.borrow_mut() = width;
            }
        });
    }
    let shortcuts = Rc::new(RefCell::new(Vec::<String>::new()));
    {
        let s = shortcuts.clone();
        ui.on_shortcut(move |name| s.borrow_mut().push(name.to_string()));
    }

    ui.show().expect("show AppWindow");
    ui.window().set_size(LogicalSize::new(W, H));
    settle();

    let content_w = W - 136.0;
    let split_left = content_w * 0.425;
    let split_right = content_w * 0.575;
    let expected_right_x = 40.0 + split_left + 56.0;
    let wave_expanded = *np_wave_width.borrow();
    assert!(
        (wave_expanded - split_left).abs() < 3.0,
        "expanded player seek bar spans the 0.85 column: {wave_expanded} vs {split_left}"
    );

    // Expanded: right SidePane surface card and large cover on the left.
    let shot = snapshot(&ui);
    let right = bounds(&shot, SURFACE, 560, shot.w, 64, shot.h - 32)
        .expect("expanded right SidePane surface must be visible");
    assert!(
        (right.0 as f32 - expected_right_x).abs() <= 3.0,
        "expanded right pane x={} vs {expected_right_x}",
        right.0
    );
    assert!(
        ((right.1 - right.0 + 1) as f32 - split_right).abs() <= 3.0,
        "expanded right pane width {} vs {split_right}",
        right.1 - right.0 + 1
    );
    let cover_expanded = bounds(&shot, COVER, 0, right.0 - 20, 64, shot.h).expect("cover visible");
    let cover_exp_x = (cover_expanded.0 + cover_expanded.1) as f32 / 2.0;
    assert!(
        cover_exp_x < 420.0,
        "expanded cover sits in the left player column: center {cover_exp_x}"
    );
    // Bundled RU catalog is active on a Russian system locale; accept both localizations.
    let collapse_label = ["Collapse side panel", "Свернуть боковую панель"];
    let expand_label = ["Expand side panel", "Развернуть боковую панель"];
    assert!(
        has_label(&ui, &collapse_label),
        "maximized header exposes an accessible collapse button: {:?}",
        button_labels(&ui)
    );
    assert!(
        !has_label(&ui, &expand_label),
        "expand label is not shown while the pane is open"
    );
    // The maximized right pane itself exposes a visible labeled pill (not only the header icon).
    let (pill_x, pill_y) = wide_button_center(&ui, &collapse_label)
        .expect("right SidePane header shows a wide labeled Hide panel pill");
    assert!(
        pill_x > expected_right_x && pill_x < right.1 as f32,
        "Hide panel pill sits on the right pane header: x={pill_x}"
    );
    assert!(
        pill_y > 64.0 && pill_y < 140.0,
        "Hide panel pill sits in the pane header row: y={pill_y}"
    );
    // Collapse via the visible pill on the right pane.
    click(&ui, pill_x, pill_y);
    assert!(
        ui.get_np_side_collapsed(),
        "the visible pane pill collapses the right pane"
    );
    settle();
    let shot = snapshot(&ui);
    assert!(
        bounds(&shot, SURFACE, 560, shot.w, 64, shot.h - 32).is_none(),
        "collapsed right SidePane must be gone from the right side of the window"
    );
    let wave_collapsed = *np_wave_width.borrow();
    let full_w = W - 80.0; // symmetric 40 px gutters to the window edges
    assert!(
        (wave_collapsed - full_w).abs() < 3.0 && wave_collapsed > wave_expanded + 400.0,
        "collapsed player controls take the full content width: {wave_collapsed} vs {full_w} (expanded {wave_expanded})"
    );
    let cover_collapsed =
        bounds(&shot, COVER, 0, shot.w, 64, shot.h).expect("cover visible collapsed");
    let cover_col_w = (cover_collapsed.1 - cover_collapsed.0 + 1) as f32;
    let cover_col_h = (cover_collapsed.3 - cover_collapsed.2 + 1) as f32;
    let cover_cx = (cover_collapsed.0 + cover_collapsed.1) as f32 / 2.0;
    assert!(
        (cover_col_w - cover_col_h).abs() <= 2.0,
        "collapsed cover stays square: {cover_col_w}x{cover_col_h}"
    );
    assert!(
        cover_collapsed.0 >= 40 && cover_collapsed.1 <= shot.w - 40,
        "collapsed cover respects symmetric 40 px gutters: {:?}",
        cover_collapsed
    );
    assert!(
        (cover_cx - W / 2.0).abs() <= 4.0,
        "collapsed player is centered in the full window: cover center {cover_cx} vs {}",
        W / 2.0
    );
    assert!(
        (cover_collapsed.3 as u32) <= shot.h - 32,
        "collapsed cover stays above bottom padding"
    );
    assert!(
        has_label(&ui, &expand_label),
        "collapsed header exposes an accessible expand button: {:?}",
        button_labels(&ui)
    );
    assert!(
        !button_labels(&ui).iter().any(|l| l == "Hide panel"
            || l == "Скрыть панель"
            || l == "Collapse side panel"
            || l == "Свернуть боковую панель"
            || l == "Collapse side panel"),
        "the pane pill is removed from the accessibility tree while collapsed: {:?}",
        button_labels(&ui)
    );
    assert_eq!(ui.get_np_tab(), "queue", "selected tab survives collapse");

    // The collapsed player shows a visible highlighted Show panel pill at the right edge.
    let (show_x, show_y) = wide_button_center(&ui, &expand_label)
        .expect("collapsed player shows a wide labeled Show panel pill");
    assert!(
        show_x > W - 260.0 && show_x < W - 30.0,
        "Show panel pill stays visible at the right edge: x={show_x}"
    );
    assert!(
        show_y > 64.0 && show_y < 150.0,
        "Show panel pill sits below the max player header: y={show_y}"
    );
    let shot = snapshot(&ui);
    let mut bright_pill_px = 0u32;
    for y in (show_y as u32).saturating_sub(14)..(show_y as u32 + 14).min(shot.h) {
        for x in (show_x as u32).saturating_sub(70)..(show_x as u32 + 70).min(shot.w) {
            let p = shot.px[(y * shot.w + x) as usize];
            // The pill is primary-tinted over the dark player body: its border/text/accent wash
            // is clearly brighter than the body pixel underneath.
            if p.r as u32 + p.g as u32 + p.b as u32 > 180 {
                bright_pill_px += 1;
            }
        }
    }
    assert!(
        bright_pill_px > 40,
        "Show panel pill paints visible highlighted content over the player body: {bright_pill_px} px"
    );
    click(&ui, show_x, show_y);
    settle();
    assert!(
        !ui.get_np_side_collapsed(),
        "the visible Show panel pill expands the side pane"
    );
    let shot = snapshot(&ui);
    let right_again = bounds(&shot, SURFACE, 560, shot.w, 64, shot.h - 32)
        .expect("expanded right SidePane surface restored");
    assert!(
        right_again.0.abs_diff(right.0) <= 2 && right_again.1.abs_diff(right.1) <= 2,
        "expand restores the right pane geometry: {:?} vs {:?}",
        right_again,
        right
    );
    let wave_restored = *np_wave_width.borrow();
    assert!(
        (wave_restored - wave_expanded).abs() < 3.0,
        "expand restores the split widths: {wave_restored} vs {wave_expanded}"
    );
    assert_eq!(
        ui.get_np_tab(),
        "queue",
        "selected tab preserved after expand"
    );

    // Header icon still works and keeps keyboard focus: Space activates it without leaking into
    // the global play-pause shortcut.
    click(&ui, 85.0, 32.0);
    assert!(
        ui.get_np_side_collapsed(),
        "header chevron button also collapses the right pane"
    );
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Space.into(),
    });
    settle();
    assert!(
        !ui.get_np_side_collapsed(),
        "Space on the focused panel toggle expands the side pane"
    );
    assert!(
        !shortcuts.borrow().iter().any(|s| s == "play-pause"),
        "Space on the toggle must not trigger the global play-pause shortcut: {:?}",
        shortcuts.borrow()
    );

    // Leaving maximized mode resets the collapse state and keeps compact layout untouched.
    click(&ui, 85.0, 32.0);
    assert!(ui.get_np_side_collapsed());
    ui.set_now_maximized(false);
    settle();
    assert!(
        !ui.get_np_side_collapsed(),
        "leaving maximized Now Playing resets the collapsed side pane"
    );
}
